//! One room's rules: who may join, what each frame does, lifetimes. Every call handles one event and
//! returns; all it knows comes from the connections' [`Member`]s and the store.

use sha2::{Digest, Sha256};

use crate::frame::{Answer, Replaces, Request, RequestKind, To, Welcome};
use crate::limits::Limits;
use crate::platform::{Alarm, Count, Key, Platform, Unavailable};
use crate::{Kind, Refusal, VERSION};

/// What travels with a connection: its member number and its use of the rate limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Member {
    pub number: u16,
    pub kind: Kind,
    /// The highest number given since the room was last empty, as far as this member was told; with the
    /// others' numbers it keeps a number from being given twice.
    highest: u16,
    window_start_us: i64,
    window_frames: u32,
    window_bytes: u32,
    /// This window's `too_fast` refusal was sent.
    warned: bool,
    /// The server closed this connection and announced that it left.
    gone: bool,
}

enum Pace {
    Within,
    /// Over a limit: the frame is dropped, refused once per window with the wait in ms.
    Over {
        refuse: Option<u32>,
    },
    /// Twice over: the connection is closed.
    Far,
}

impl Member {
    fn new(number: u16, highest: u16, kind: Kind, now_us: i64) -> Member {
        Member { number, kind, highest: highest.max(number), window_start_us: now_us, window_frames: 0, window_bytes: 0, warned: false, gone: false }
    }

    fn top(&self) -> u16 {
        self.number.max(self.highest)
    }

    fn pace(&mut self, len: usize, now_us: i64, limits: &Limits) -> Pace {
        if !(self.window_start_us..self.window_start_us + Limits::WINDOW_US).contains(&now_us) {
            *self = Member { window_start_us: now_us, window_frames: 0, window_bytes: 0, warned: false, ..*self };
        }
        self.window_frames = self.window_frames.saturating_add(1);
        self.window_bytes = self.window_bytes.saturating_add(u32::try_from(len).unwrap_or(u32::MAX));
        let over = |used: u32, limit: u32, times: u64| u64::from(used) > u64::from(limit) * times;
        if over(self.window_frames, limits.frames_per_minute, 2) || over(self.window_bytes, limits.bytes_per_minute, 2) {
            Pace::Far
        } else if over(self.window_frames, limits.frames_per_minute, 1) || over(self.window_bytes, limits.bytes_per_minute, 1) {
            let wait_ms = (self.window_start_us + Limits::WINDOW_US - now_us + 999) / 1000;
            Pace::Over { refuse: (!std::mem::replace(&mut self.warned, true)).then(|| u32::try_from(wait_ms).unwrap_or(u32::MAX)) }
        } else {
            Pace::Within
        }
    }
}

/// A room handling one event on its shell's [`Platform`].
pub struct Room<'a, P: Platform> {
    p: &'a mut P,
    limits: &'a Limits,
}

impl<'a, P: Platform> Room<'a, P> {
    pub fn new(platform: &'a mut P, limits: &'a Limits) -> Room<'a, P> {
        Room { p: platform, limits }
    }

    /// The connections that are members now.
    fn members(&self) -> Vec<(P::Conn, Member)> {
        self.p.connections().into_iter().filter_map(|c| self.p.member(c).filter(|m| !m.gone).map(|m| (c, m))).collect()
    }

    async fn load_time(&mut self, key: Key) -> Result<Option<i64>, Unavailable> {
        Ok(self.p.load(key).await?.and_then(|v| Some(i64::from_be_bytes(v.try_into().ok()?))))
    }

    /// A connection the shell accepted for this room, from `address`, asking for a `kind` of room: it
    /// becomes a member, or is closed with the reason. `ours` when the server is open to it anyway
    /// ([`crate::Access::admits`]).
    pub async fn join(&mut self, conn: P::Conn, kind: Kind, address: &str, ours: bool) {
        if let Err(refusal) = self.admit(conn, kind, address, ours).await {
            self.p.count(Count::Refused(refusal));
            self.p.close(conn, refusal);
        }
    }

    async fn admit(&mut self, conn: P::Conn, kind: Kind, address: &str, ours: bool) -> Result<(), Refusal> {
        let others = self.members();
        // Anyone the host sent the link may join a jam, once it runs. Everything else is for the operator's devices.
        if !ours && (kind != Kind::Jam || others.is_empty()) {
            return Err(Refusal::AuthRequired);
        }
        let now = self.p.now_us();
        let unavailable = |_: Unavailable| Refusal::Unavailable;
        let active = others.first().map(|(_, m)| m.kind);
        if active.is_some_and(|k| k != kind) {
            return Err(Refusal::WrongKind);
        }
        // A live room already knows its kind. Only the matching lifetime can need a refresh.
        let opened = if active.is_none() || kind == Kind::Meeting { self.load_time(Key::Opened).await.map_err(unavailable)? } else { None };
        let seen = if (active.is_none() && opened.is_none()) || kind == Kind::Group { self.load_time(Key::Seen).await.map_err(unavailable)? } else { None };
        if (opened.is_some() && kind != Kind::Meeting) || (seen.is_some() && kind != Kind::Group) {
            return Err(Refusal::WrongKind);
        }
        if opened.is_some_and(|o| now >= o + self.limits.meeting_lifetime_us) {
            return Err(Refusal::RoomClosed);
        }
        let joins = if kind == Kind::Meeting {
            self.p.load(Key::Joins).await.map_err(unavailable)?.and_then(|v| Some(u32::from_be_bytes(v.try_into().ok()?))).unwrap_or(0)
        } else {
            0
        };
        // Used up: a short pairing code's room is not tried again and again.
        if joins >= self.limits.meeting_joins {
            return Err(Refusal::RoomClosed);
        }
        if others.len() >= usize::from(self.limits.members(kind)) {
            return Err(Refusal::RoomFull);
        }
        if others.is_empty() && !self.p.may_open_room(address).await {
            return Err(Refusal::TooManyRooms);
        }
        let retired = if seen.is_some() && others.is_empty() { self.p.load(Key::Retired).await.map_err(unavailable)? } else { None };
        let closes_at = match kind {
            Kind::Meeting => {
                let joins = (joins + 1).to_be_bytes();
                let opened = match opened {
                    Some(opened) => {
                        self.p.commit(&[(Key::Joins, &joins)], &[], Alarm::Keep).await.map_err(unavailable)?;
                        opened
                    }
                    None => {
                        self.p
                            .commit(&[(Key::Opened, &now.to_be_bytes()), (Key::Joins, &joins)], &[], Alarm::At(now + self.limits.meeting_lifetime_us))
                            .await
                            .map_err(unavailable)?;
                        now
                    }
                };
                Some(opened + self.limits.meeting_lifetime_us)
            }
            Kind::Group => {
                if seen.is_some() {
                    let alarm = self.copy_alarm(now).await.map_err(unavailable)?;
                    self.p.commit(&[(Key::Seen, &now.to_be_bytes())], &[], alarm).await.map_err(unavailable)?;
                }
                None
            }
            Kind::Jam => None,
        };
        let highest = others.iter().map(|(_, m)| m.top()).max().unwrap_or(0);
        let number = match highest.checked_add(1) {
            Some(next) => next,
            None => (1..=u16::MAX).find(|n| others.iter().all(|(_, m)| m.number != *n)).ok_or(Refusal::RoomFull)?,
        };
        let me = Member::new(number, highest, kind, now);
        self.p.set_member(conn, &me);
        let welcome = Welcome {
            version: VERSION,
            kind,
            you: number,
            max_frame: self.limits.max_frame,
            frames_per_minute: self.limits.frames_per_minute,
            bytes_per_minute: self.limits.bytes_per_minute,
            max_members: self.limits.members(kind),
            closes_at,
            others: others.iter().map(|(_, m)| m.number).collect(),
        };
        self.p.send(conn, &Answer::Welcome(welcome).encode());
        let joined = Answer::Joined(number).encode();
        for (c, _) in &others {
            self.p.send(*c, &joined);
        }
        self.p.count(Count::Joined);
        if let Some(blob) = retired {
            self.retire(&blob);
        }
        if others.is_empty() {
            self.p.count(Count::RoomOpened);
        }
        Ok(())
    }

    /// A binary frame from a connection.
    pub async fn frame(&mut self, conn: P::Conn, frame: &[u8]) {
        let Some(mut me) = self.p.member(conn).filter(|m| !m.gone) else { return };
        let now = self.p.now_us();
        let request = RequestKind::of(frame);
        match me.pace(frame.len(), now, self.limits) {
            Pace::Within => self.p.set_member(conn, &me),
            Pace::Over { refuse } => {
                self.p.set_member(conn, &me);
                if let Some(wait_ms) = refuse {
                    self.refuse(conn, request, Refusal::TooFast, wait_ms);
                }
                return;
            }
            Pace::Far => return self.drop_member(conn, me, Refusal::TooFast),
        }
        let most = match request {
            RequestKind::KeptPut | RequestKind::KeptSwap => self.limits.largest_frame(),
            _ => self.limits.max_frame as usize,
        };
        if frame.len() > most {
            return self.refuse(conn, request, Refusal::TooLarge, 0);
        }
        let Some(parsed) = Request::parse(frame) else { return self.drop_member(conn, me, Refusal::BadRequest) };
        let kept =
            matches!(parsed, Request::KeptGet | Request::KeptPut { .. } | Request::KeptDelete { .. } | Request::KeptSwap { .. } | Request::KeptOff { .. });
        if kept && me.kind != Kind::Group {
            return self.drop_member(conn, me, Refusal::BadRequest);
        }
        let result = match parsed {
            Request::SendAll(payload) => {
                let message = Answer::Message { from: me.number, to: To::Everyone, payload }.encode();
                for c in self.p.connections() {
                    if c != conn && self.p.member(c).is_some_and(|m| !m.gone) {
                        self.p.send(c, &message);
                    }
                }
                self.p.count(Count::Message);
                Ok(())
            }
            Request::SendTo { member, payload } => {
                match self.p.connections().into_iter().find(|&c| c != conn && self.p.member(c).is_some_and(|m| !m.gone && m.number == member)) {
                    Some(c) => {
                        self.p.send(c, &Answer::Message { from: me.number, to: To::You, payload }.encode());
                        self.p.count(Count::Message);
                    }
                    None => self.refuse(conn, request, Refusal::NoMember, 0),
                }
                Ok(())
            }
            Request::Time { t1 } => {
                let t3 = self.p.now_us();
                self.p.send(conn, &Answer::Time { t1, t2: now, t3 }.encode());
                Ok(())
            }
            Request::KeptGet => self.get_kept(conn).await,
            Request::KeptPut { secret, blob } => self.put_kept(conn, request, secret, None, blob, now).await,
            Request::KeptSwap { secret, replaces, blob } => self.put_kept(conn, request, secret, Some(replaces), blob, now).await,
            Request::KeptOff { secret, marker, expected } => self.kept_off(conn, secret, marker, expected, now).await,
            Request::KeptDelete { secret } => self.delete_kept(conn, secret).await,
        };
        if result.is_err() {
            self.refuse(conn, request, Refusal::Unavailable, 0);
        }
    }

    /// Checks `secret` against the stored one: refused when it differs; Some when none is stored, the
    /// hash to store once the request succeeds.
    async fn secret(&mut self, conn: P::Conn, request: RequestKind, secret: &[u8]) -> Result<Result<Option<Vec<u8>>, ()>, Unavailable> {
        let hash = Sha256::digest(secret).to_vec();
        Ok(match self.p.load(Key::Secret).await? {
            Some(stored) if !same(&stored, &hash) => {
                self.refuse(conn, request, Refusal::WrongSecret, 0);
                Err(())
            }
            Some(_) => Ok(None),
            None => Ok(Some(hash)),
        })
    }

    async fn off_marker(&mut self) -> Result<Option<[u8; 32]>, Unavailable> {
        match self.p.load(Key::Off).await? {
            None => Ok(None),
            // Protocol v1 stored an empty marker.
            Some(bytes) if bytes.is_empty() => Ok(Some([0; 32])),
            Some(bytes) => bytes.try_into().map(Some).map_err(|_| Unavailable),
        }
    }

    async fn get_kept(&mut self, conn: P::Conn) -> Result<(), Unavailable> {
        let reply = match self.p.load(Key::Kept).await? {
            Some(blob) => Answer::Kept(Some(&blob)).encode(),
            None => match self.off_marker().await? {
                Some(marker) => Answer::Off(&marker).encode(),
                None => Answer::Kept(None).encode(),
            },
        };
        self.p.send(conn, &reply);
        Ok(())
    }

    // A disconnected device may need the same handoff later. No connection
    // can publish to the old room or replace a committed handoff.
    fn retire(&mut self, blob: &[u8]) {
        let reply = Answer::Retired(blob).encode();
        for (c, mut member) in self.members() {
            member.gone = true;
            self.p.set_member(c, &member);
            self.p.send(c, &reply);
            self.p.count(Count::Left);
        }
    }

    /// Store the kept copy or retire the room with a sealed handoff.
    async fn put_kept(
        &mut self,
        conn: P::Conn,
        request: RequestKind,
        secret: &[u8],
        replaces: Option<Replaces<'_>>,
        blob: &[u8],
        now: i64,
    ) -> Result<(), Unavailable> {
        if blob.len() > self.limits.max_kept as usize {
            self.refuse(conn, request, Refusal::TooLarge, 0);
            return Ok(());
        }
        let Ok(new_secret) = self.secret(conn, request, secret).await? else { return Ok(()) };
        if let Some(Replaces::Retire { keep }) = replaces {
            if keep && self.p.load(Key::Off).await?.is_some() {
                self.refuse(conn, request, Refusal::KeptOff, 0);
                return Ok(());
            }
            self.save_copy(new_secret, (Key::Retired, blob), &[Key::Kept, Key::Off], now).await?;
            self.retire(blob);
            return Ok(());
        }
        let off = self.off_marker().await?;
        let kept = if replaces.is_some() { self.p.load(Key::Kept).await? } else { None };
        let fits = match (replaces, &kept) {
            (Some(Replaces::Off(marker)), None) if off.as_ref().is_none_or(|current| same(current, marker)) => Ok(()),
            _ if off.is_some() => Err(Refusal::KeptOff),
            (None, _) | (Some(Replaces::Nothing), None) => Ok(()),
            (Some(Replaces::Copy(hash)), Some(k)) if same(hash, &Sha256::digest(k)) => Ok(()),
            _ => Err(Refusal::Changed),
        };
        if let Err(refusal) = fits {
            self.refuse(conn, request, refusal, 0);
            return Ok(());
        }
        self.save_copy(new_secret, (Key::Kept, blob), if off.is_some() { &[Key::Off] } else { &[] }, now).await?;
        self.p.send(conn, &Answer::Done(request).encode());
        Ok(())
    }

    /// Deletes the kept copy and leaves the off marker, kept as long as a copy would be.
    async fn kept_off(&mut self, conn: P::Conn, secret: &[u8], marker: &[u8], expected: Option<&[u8; 32]>, now: i64) -> Result<(), Unavailable> {
        let Ok(new_secret) = self.secret(conn, RequestKind::KeptOff, secret).await? else { return Ok(()) };
        if let Some(hash) = expected
            && self.p.load(Key::Kept).await?.is_none_or(|blob| !same(hash, &Sha256::digest(blob)))
        {
            self.refuse(conn, RequestKind::KeptOff, Refusal::Changed, 0);
            return Ok(());
        }
        self.save_copy(new_secret, (Key::Off, marker), &[Key::Kept], now).await?;
        self.p.send(conn, &Answer::Done(RequestKind::KeptOff).encode());
        Ok(())
    }

    /// An earlier alarm will read the new deadline. A failed alarm can run out of retries.
    async fn copy_alarm(&mut self, now: i64) -> Result<Alarm, Unavailable> {
        let deadline = now + self.limits.kept_lifetime_us;
        Ok(match self.p.alarm_at_us().await? {
            Some(at) if at <= deadline => Alarm::Keep,
            _ => Alarm::At(deadline),
        })
    }

    async fn save_copy(&mut self, new_secret: Option<Vec<u8>>, value: (Key, &[u8]), erase: &[Key], now: i64) -> Result<(), Unavailable> {
        match new_secret {
            Some(hash) => {
                let seen = now.to_be_bytes();
                let put = [value, (Key::Secret, &hash), (Key::Seen, &seen)];
                self.p.commit(&put, erase, Alarm::At(now + self.limits.kept_lifetime_us)).await
            }
            None => {
                let alarm = self.copy_alarm(now).await?;
                self.p.commit(&[value], erase, alarm).await
            }
        }
    }

    async fn delete_kept(&mut self, conn: P::Conn, secret: &[u8]) -> Result<(), Unavailable> {
        match self.p.load(Key::Secret).await? {
            Some(stored) if !same(&stored, &Sha256::digest(secret)) => {
                self.refuse(conn, RequestKind::KeptDelete, Refusal::WrongSecret, 0);
                return Ok(());
            }
            Some(_) => {
                self.p.commit(&[], &Key::COPY, Alarm::Clear).await?;
            }
            None => {}
        }
        self.p.send(conn, &Answer::Done(RequestKind::KeptDelete).encode());
        Ok(())
    }

    /// A text frame other than the keep-alive.
    pub fn text(&mut self, conn: P::Conn) {
        if let Some(me) = self.p.member(conn).filter(|m| !m.gone) {
            self.drop_member(conn, me, Refusal::BadRequest);
        }
    }

    /// The connection closed, or the network dropped it. The shell may still list it afterwards.
    pub fn closed(&mut self, conn: P::Conn) {
        if let Some(me) = self.p.member(conn).filter(|m| !m.gone) {
            self.leave(conn, me);
        }
    }

    /// The room's alarm rang: a meeting room closes or is forgotten, an unused kept copy is deleted.
    pub async fn alarm(&mut self) -> Result<(), Unavailable> {
        let now = self.p.now_us();
        if let Some(opened) = self.load_time(Key::Opened).await? {
            let closes = opened + self.limits.meeting_lifetime_us;
            let forgotten = closes + self.limits.meeting_closed_us;
            if now >= closes {
                for (c, mut m) in self.members() {
                    m.gone = true;
                    self.p.set_member(c, &m);
                    self.p.count(Count::Left);
                    self.p.close(c, Refusal::RoomClosed);
                }
                if now >= forgotten {
                    return self.p.commit(&[], &Key::ALL, Alarm::Clear).await;
                }
                return self.p.commit(&[], &[], Alarm::At(forgotten)).await;
            }
            return self.p.commit(&[], &[], Alarm::At(closes)).await;
        }
        if let Some(seen) = self.load_time(Key::Seen).await? {
            if !self.members().is_empty() {
                return self.p.commit(&[(Key::Seen, &now.to_be_bytes())], &[], Alarm::At(now + self.limits.kept_lifetime_us)).await;
            }
            let mut ends = seen + self.limits.kept_lifetime_us;
            // Read only once a copy would go: a retired room is rare, and its handoff stays longer.
            if now >= ends && self.p.load(Key::Retired).await?.is_some() {
                ends = seen + self.limits.retired_lifetime_us.max(self.limits.kept_lifetime_us);
            }
            if now >= ends {
                return self.p.commit(&[], &Key::COPY, Alarm::Clear).await;
            }
            return self.p.commit(&[], &[], Alarm::At(ends)).await;
        }
        self.p.commit(&[], &[], Alarm::Clear).await
    }

    fn refuse(&mut self, conn: P::Conn, request: RequestKind, refusal: Refusal, retry_after_ms: u32) {
        self.p.count(Count::Refused(refusal));
        self.p.send(conn, &Answer::Refused { request, refusal, retry_after_ms }.encode());
    }

    /// Closes a member's connection for a refusal; the others hear that it left.
    fn drop_member(&mut self, conn: P::Conn, me: Member, refusal: Refusal) {
        self.leave(conn, me);
        self.p.count(Count::Refused(refusal));
        self.p.close(conn, refusal);
    }

    fn leave(&mut self, conn: P::Conn, mut me: Member) {
        me.gone = true;
        self.p.set_member(conn, &me);
        let left = Answer::Left(me.number).encode();
        for (c, mut m) in self.members() {
            self.p.send(c, &left);
            if m.highest < me.top() {
                m.highest = me.top();
                self.p.set_member(c, &m);
            }
        }
        self.p.count(Count::Left);
    }
}

/// Compares two hashes in time that does not depend on where they differ.
pub(crate) fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}
