//! The room's rules on a fake shell whose clock the test moves.

use std::collections::HashMap;
use std::future::Future;
use std::task::{Context, Poll, Waker};

use crate::*;

const MINUTE: i64 = 60_000_000;
const DAY: i64 = 24 * 60 * MINUTE;
const START: i64 = 1_800_000_000_000_000;

/// Runs a room's call to its end: the fake shell never makes it wait.
fn run<F: Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    match f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("a room call waited on the fake shell"),
    }
}

/// One room as a shell holds it.
#[derive(Default)]
struct Shell {
    now: i64,
    open: Vec<u32>,
    members: HashMap<u32, Member>,
    inbox: HashMap<u32, Vec<Vec<u8>>>,
    closed: HashMap<u32, Refusal>,
    store: HashMap<Key, Vec<u8>>,
    alarm: Option<i64>,
    rooms_allowed: Option<u32>,
    store_broken: bool,
    counts: Vec<Count>,
    writes: Vec<(Vec<Key>, Alarm)>,
}

impl Platform for Shell {
    type Conn = u32;
    fn now_us(&self) -> i64 {
        self.now
    }
    fn connections(&self) -> Vec<u32> {
        self.open.clone()
    }
    fn member(&self, conn: u32) -> Option<Member> {
        self.members.get(&conn).copied()
    }
    fn set_member(&mut self, conn: u32, member: &Member) {
        self.members.insert(conn, *member);
    }
    fn send(&mut self, conn: u32, frame: &[u8]) {
        assert!(!self.closed.contains_key(&conn), "sent to closed connection {conn}");
        self.inbox.entry(conn).or_default().push(frame.to_vec());
    }
    fn close(&mut self, conn: u32, refusal: Refusal) {
        self.closed.insert(conn, refusal);
    }
    fn count(&mut self, what: Count) {
        self.counts.push(what);
    }
    async fn load(&mut self, key: Key) -> Result<Option<Vec<u8>>, Unavailable> {
        if self.store_broken { Err(Unavailable) } else { Ok(self.store.get(&key).cloned()) }
    }
    async fn alarm_at_us(&mut self) -> Result<Option<i64>, Unavailable> {
        Ok(self.alarm)
    }

    async fn commit(&mut self, put: &[(Key, &[u8])], erase: &[Key], alarm: Alarm) -> Result<(), Unavailable> {
        if self.store_broken {
            return Err(Unavailable);
        }
        self.writes.push((put.iter().map(|(key, _)| *key).collect(), alarm));
        self.store.extend(put.iter().map(|(key, value)| (*key, value.to_vec())));
        for key in erase {
            self.store.remove(key);
        }
        match alarm {
            Alarm::Keep => {}
            Alarm::At(at) => self.alarm = Some(at),
            Alarm::Clear => self.alarm = None,
        }
        Ok(())
    }
    async fn may_open_room(&mut self, _address: &str) -> bool {
        match &mut self.rooms_allowed {
            Some(0) => false,
            Some(n) => {
                *n -= 1;
                true
            }
            None => true,
        }
    }
}

struct Rig {
    shell: Shell,
    limits: Limits,
    next: u32,
    /// The connections that join are the operator's devices, or the server is open.
    ours: bool,
}

impl Rig {
    fn new() -> Rig {
        Rig::with(Limits::default())
    }

    fn with(limits: Limits) -> Rig {
        Rig { shell: Shell { now: START, ..Shell::default() }, limits, next: 0, ours: true }
    }

    fn room(&mut self) -> Room<'_, Shell> {
        Room::new(&mut self.shell, &self.limits)
    }

    /// A connection accepted and handed to the room; its frames so far are taken.
    fn join(&mut self, kind: Kind) -> u32 {
        self.next += 1;
        let (conn, ours) = (self.next, self.ours);
        self.shell.open.push(conn);
        run(self.room().join(conn, kind, "198.51.100.7", ours));
        conn
    }

    /// Joins and returns the welcome; panics when refused.
    fn member(&mut self, kind: Kind) -> (u32, Welcome) {
        let conn = self.join(kind);
        assert_eq!(self.shell.closed.get(&conn), None, "refused");
        match self.take(conn).as_slice() {
            [first] => match Answer::parse(first) {
                Some(Answer::Welcome(w)) => (conn, w),
                other => panic!("first frame {other:?}"),
            },
            other => panic!("frames {other:?}"),
        }
    }

    fn refused(&mut self, kind: Kind) -> Refusal {
        let conn = self.join(kind);
        self.leave(conn);
        assert!(self.take(conn).is_empty());
        self.shell.closed[&conn]
    }

    fn send(&mut self, conn: u32, request: Request) {
        let frame = request.encode();
        run(self.room().frame(conn, &frame));
    }

    fn take(&mut self, conn: u32) -> Vec<Vec<u8>> {
        self.shell.inbox.remove(&conn).unwrap_or_default()
    }

    /// The connection closed: the shell tells the room and forgets it.
    fn leave(&mut self, conn: u32) {
        self.room().closed(conn);
        self.shell.open.retain(|c| *c != conn);
        self.shell.members.remove(&conn);
    }

    /// Moves the clock, ringing the alarm at its time on the way.
    fn wait(&mut self, us: i64) {
        let end = self.shell.now + us;
        while let Some(at) = self.shell.alarm.filter(|at| *at <= end) {
            self.shell.now = self.shell.now.max(at);
            self.shell.alarm = None;
            run(self.room().alarm()).unwrap();
        }
        self.shell.now = end;
    }
}

fn joined(n: u16) -> Vec<u8> {
    Answer::Joined(n).encode()
}
fn left(n: u16) -> Vec<u8> {
    Answer::Left(n).encode()
}
fn message(from: u16, to: To, payload: &[u8]) -> Vec<u8> {
    Answer::Message { from, to, payload }.encode()
}
fn refused(request: RequestKind, refusal: Refusal, retry_after_ms: u32) -> Vec<u8> {
    Answer::Refused { request, refusal, retry_after_ms }.encode()
}

#[test]
fn members_hear_who_comes_and_goes() {
    let mut rig = Rig::new();
    let (a, wa) = rig.member(Kind::Group);
    assert_eq!((wa.you, wa.others.as_slice(), wa.closes_at), (1, &[][..], None));
    let (b, wb) = rig.member(Kind::Group);
    assert_eq!((wb.you, wb.others.as_slice()), (2, &[1][..]));
    assert_eq!(rig.take(a), [joined(2)]);
    rig.leave(b);
    assert_eq!(rig.take(a), [left(2)]);
}

#[test]
fn a_number_is_not_given_twice_while_the_room_has_members() {
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Jam);
    let (b, _) = rig.member(Kind::Jam);
    rig.leave(b);
    let (c, wc) = rig.member(Kind::Jam);
    assert_eq!(wc.you, 3, "2 left but was given");
    rig.leave(c);
    // The member that remembers 3 is the only one left; a newcomer still gets 4.
    let (d, wd) = rig.member(Kind::Jam);
    assert_eq!((wd.you, wd.others.as_slice()), (4, &[1][..]));
    rig.leave(a);
    rig.leave(d);
    let (_, we) = rig.member(Kind::Jam);
    assert_eq!(we.you, 1, "an empty room numbers from 1 again");
}

#[test]
fn messages_pass_unchanged_to_the_others_or_to_one() {
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Jam);
    let (b, _) = rig.member(Kind::Jam);
    let (c, _) = rig.member(Kind::Jam);
    rig.take(a);
    rig.take(b);
    rig.send(a, Request::SendAll(b"\x00sealed\xff"));
    assert_eq!(rig.take(b), [message(1, To::Everyone, b"\x00sealed\xff")]);
    assert_eq!(rig.take(c), [message(1, To::Everyone, b"\x00sealed\xff")]);
    assert!(rig.take(a).is_empty(), "the sender gets its own message back");
    rig.send(c, Request::SendTo { member: 2, payload: b"you" });
    assert_eq!(rig.take(b), [message(3, To::You, b"you")]);
    assert!(rig.take(a).is_empty());
    for member in [9, 3] {
        rig.send(c, Request::SendTo { member, payload: b"x" });
        assert_eq!(rig.take(c), [refused(RequestKind::SendTo, Refusal::NoMember, 0)], "to {member}");
    }
}

#[test]
fn a_frame_over_the_limit_is_refused_and_the_member_stays() {
    let mut rig = Rig::with(Limits { max_frame: 100, ..Limits::default() });
    let (a, _) = rig.member(Kind::Group);
    let (b, _) = rig.member(Kind::Group);
    rig.take(a);
    rig.send(a, Request::SendAll(&[0; 100]));
    assert_eq!(rig.take(a), [refused(RequestKind::SendAll, Refusal::TooLarge, 0)]);
    assert!(rig.take(b).is_empty());
    rig.send(a, Request::SendAll(&[0; 99]));
    assert_eq!(rig.take(b).len(), 1);
}

#[test]
fn a_kept_copy_may_be_larger_than_a_frame_up_to_its_own_limit() {
    let mut rig = Rig::with(Limits { max_frame: 100, max_kept: 300, ..Limits::default() });
    let (a, _) = rig.member(Kind::Group);
    let secret = [3; SECRET_LEN];
    let (fits, over) = (vec![7; 300], vec![7; 301]);
    for (request, refused_kind) in [
        (Request::KeptPut { secret: &secret, blob: &over }, RequestKind::KeptPut),
        (Request::KeptSwap { secret: &secret, replaces: Replaces::Nothing, blob: &over }, RequestKind::KeptSwap),
    ] {
        rig.send(a, request);
        assert_eq!(rig.take(a), [refused(refused_kind, Refusal::TooLarge, 0)]);
    }
    rig.send(a, Request::KeptSwap { secret: &secret, replaces: Replaces::Nothing, blob: &fits });
    rig.send(a, Request::KeptGet);
    assert_eq!(rig.take(a), [Answer::Done(RequestKind::KeptSwap).encode(), Answer::Kept(Some(&fits)).encode()]);
    rig.send(a, Request::SendAll(&fits));
    assert_eq!(rig.take(a), [refused(RequestKind::SendAll, Refusal::TooLarge, 0)], "only a copy may pass the frame limit");
}

#[test]
fn the_rate_limits_refuse_once_then_close_at_twice() {
    for limits in [Limits { frames_per_minute: 3, ..Limits::default() }, Limits { bytes_per_minute: 30, ..Limits::default() }] {
        let mut rig = Rig::with(limits.clone());
        let (a, _) = rig.member(Kind::Jam);
        let (b, _) = rig.member(Kind::Jam);
        rig.take(a);
        // Frames of 10 bytes: the fourth is over either limit, the seventh twice over.
        let frame = Request::SendAll(&[7; 9]);
        for _ in 0..3 {
            rig.send(a, frame.clone());
        }
        assert_eq!(rig.take(b).len(), 3, "{limits:?}");
        rig.shell.now += 20_000_000;
        rig.send(a, frame.clone());
        assert_eq!(rig.take(a), [refused(RequestKind::SendAll, Refusal::TooFast, 40_000)]);
        rig.send(a, frame.clone());
        rig.send(a, frame.clone());
        assert!(rig.take(a).is_empty(), "refused again in the same minute");
        assert!(rig.take(b).is_empty());
        rig.send(a, frame.clone());
        assert_eq!(rig.shell.closed.get(&a), Some(&Refusal::TooFast));
        assert_eq!(rig.take(b), [left(1)]);
    }
}

#[test]
fn a_new_minute_starts_the_count_again() {
    let mut rig = Rig::with(Limits { frames_per_minute: 2, ..Limits::default() });
    let (a, _) = rig.member(Kind::Jam);
    let (b, _) = rig.member(Kind::Jam);
    rig.take(a);
    for _ in 0..3 {
        rig.send(a, Request::SendAll(b"x"));
    }
    assert_eq!(rig.take(b).len(), 2);
    rig.wait(MINUTE);
    for _ in 0..2 {
        rig.send(a, Request::SendAll(b"x"));
    }
    assert_eq!(rig.take(b).len(), 2);
    assert_eq!(rig.shell.closed.get(&a), None);
}

#[test]
fn time_answers_with_the_server_clock() {
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Jam);
    rig.send(a, Request::Time { t1: -42 });
    assert_eq!(rig.take(a), [Answer::Time { t1: -42, t2: START, t3: START }.encode()]);
}

#[test]
fn rooms_refuse_the_wrong_kind_and_the_member_too_many() {
    let mut rig = Rig::with(Limits { max_members: 3, ..Limits::default() });
    for _ in 0..3 {
        rig.member(Kind::Group);
    }
    assert_eq!(rig.refused(Kind::Jam), Refusal::WrongKind);
    assert_eq!(rig.refused(Kind::Group), Refusal::RoomFull);

    let mut rig = Rig::new();
    rig.member(Kind::Meeting);
    rig.member(Kind::Meeting);
    assert_eq!(rig.refused(Kind::Meeting), Refusal::RoomFull);
}

#[test]
fn a_meeting_room_closes_after_its_lifetime_and_stays_closed_an_hour() {
    let mut rig = Rig::new();
    let (a, wa) = rig.member(Kind::Meeting);
    assert_eq!(wa.closes_at, Some(START + 5 * MINUTE));
    rig.wait(4 * MINUTE);
    let (b, wb) = rig.member(Kind::Meeting);
    assert_eq!(wb.closes_at, wa.closes_at, "the second member opened it again");
    rig.take(a);
    rig.wait(MINUTE - 1);
    assert!(rig.shell.closed.is_empty());
    rig.wait(1);
    assert_eq!((rig.shell.closed.get(&a), rig.shell.closed.get(&b)), (Some(&Refusal::RoomClosed), Some(&Refusal::RoomClosed)));
    rig.leave(a);
    rig.leave(b);
    rig.wait(59 * MINUTE);
    assert_eq!(rig.refused(Kind::Meeting), Refusal::RoomClosed);
    assert_eq!(rig.refused(Kind::Group), Refusal::WrongKind);
    rig.wait(MINUTE);
    assert!(rig.shell.store.is_empty());
    let (_, wc) = rig.member(Kind::Meeting);
    assert_eq!(wc.closes_at, Some(rig.shell.now + 5 * MINUTE));
}

#[test]
fn a_meeting_room_admits_its_joins_only_so_often() {
    let mut rig = Rig::new();
    let (keeps, _) = rig.member(Kind::Meeting);
    for _ in 1..rig.limits.meeting_joins {
        let (tries, _) = rig.member(Kind::Meeting);
        rig.leave(tries);
    }
    assert_eq!(rig.refused(Kind::Meeting), Refusal::RoomClosed, "used up, though one seat is free");
    assert!(!rig.shell.closed.contains_key(&keeps), "who is in stays");
    rig.wait(5 * MINUTE + 60 * MINUTE);
    assert!(rig.shell.store.is_empty(), "the count goes with the room");
    rig.member(Kind::Meeting);
}

#[test]
fn a_late_alarm_closes_the_meeting_before_reusing_its_name() {
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Meeting);
    rig.shell.now += rig.limits.meeting_lifetime_us + rig.limits.meeting_closed_us;
    run(rig.room().alarm()).unwrap();
    assert_eq!(rig.shell.closed.get(&a), Some(&Refusal::RoomClosed));
    let (_, welcome) = rig.member(Kind::Jam);
    assert!(welcome.others.is_empty());
}

#[test]
fn a_jam_room_keeps_nothing_after_its_last_member() {
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Jam);
    let (b, _) = rig.member(Kind::Jam);
    rig.send(a, Request::SendAll(b"x"));
    rig.send(b, Request::Time { t1: 0 });
    rig.leave(a);
    rig.leave(b);
    assert!(rig.shell.store.is_empty());
    assert_eq!(rig.shell.alarm, None);
    rig.member(Kind::Group);
    assert_eq!(rig.shell.counts.iter().filter(|c| **c == Count::RoomOpened).count(), 2);
}

#[test]
fn a_group_that_never_keeps_a_copy_stores_nothing() {
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Group);
    let (b, _) = rig.member(Kind::Group);
    rig.send(a, Request::SendAll(b"x"));
    rig.send(b, Request::KeptGet);
    assert_eq!(rig.take(b).last(), Some(&Answer::Kept(None).encode()));
    rig.leave(a);
    rig.leave(b);
    assert!(rig.shell.store.is_empty());
    assert_eq!(rig.shell.alarm, None);
}

#[test]
fn the_kept_copy_needs_its_secret_to_change() {
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Group);
    let (b, _) = rig.member(Kind::Group);
    rig.take(a);
    let (right, wrong) = ([1; SECRET_LEN], [2; SECRET_LEN]);
    rig.send(a, Request::KeptPut { secret: &right, blob: b"v1" });
    assert_eq!(rig.take(a), [Answer::Done(RequestKind::KeptPut).encode()]);
    assert!(!rig.shell.store.values().any(|v| v == &right), "the secret itself was stored");
    rig.send(b, Request::KeptGet);
    assert_eq!(rig.take(b), [Answer::Kept(Some(b"v1")).encode()]);
    rig.send(b, Request::KeptPut { secret: &wrong, blob: b"evil" });
    rig.send(b, Request::KeptDelete { secret: &wrong });
    assert_eq!(rig.take(b), [refused(RequestKind::KeptPut, Refusal::WrongSecret, 0), refused(RequestKind::KeptDelete, Refusal::WrongSecret, 0)]);
    rig.send(b, Request::KeptPut { secret: &right, blob: b"v2" });
    rig.send(b, Request::KeptGet);
    assert_eq!(rig.take(b), [Answer::Done(RequestKind::KeptPut).encode(), Answer::Kept(Some(b"v2")).encode()]);
    rig.send(a, Request::KeptDelete { secret: &right });
    rig.send(a, Request::KeptGet);
    assert_eq!(rig.take(a), [Answer::Done(RequestKind::KeptDelete).encode(), Answer::Kept(None).encode()]);
    assert!(rig.shell.store.is_empty());
    rig.send(b, Request::KeptPut { secret: &wrong, blob: b"v3" });
    assert_eq!(rig.take(b), [Answer::Done(RequestKind::KeptPut).encode()], "a new secret after the delete");
}

#[test]
fn replacing_a_copy_writes_only_the_new_blob() {
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Group);
    let secret = &[1; SECRET_LEN];
    rig.send(a, Request::KeptPut { secret, blob: b"first" });
    assert_eq!(rig.shell.writes.len(), 1);
    rig.wait(MINUTE);
    rig.send(a, Request::KeptPut { secret, blob: b"second" });
    assert_eq!(&rig.shell.writes[1..], [(vec![Key::Kept], Alarm::Keep)]);
    rig.leave(a);
    rig.wait(rig.limits.kept_lifetime_us - MINUTE);
    assert!(rig.shell.store.is_empty());
}

#[test]
fn a_swap_saves_only_over_the_copy_it_names() {
    use crate::frame::Replaces;
    use sha2::{Digest, Sha256};
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Group);
    let (b, _) = rig.member(Kind::Group);
    rig.take(a);
    let secret = [1; SECRET_LEN];
    let hash = |blob: &[u8]| -> [u8; 32] { Sha256::digest(blob).into() };
    rig.send(a, Request::KeptSwap { secret: &secret, replaces: Replaces::Nothing, blob: b"v1" });
    assert_eq!(rig.take(a), [Answer::Done(RequestKind::KeptSwap).encode()]);
    let v1 = hash(b"v1");
    rig.send(a, Request::KeptSwap { secret: &secret, replaces: Replaces::Copy(&v1), blob: b"a2" });
    // b read v1 too, then saves after a: refused, it reads again and saves over a's.
    rig.send(b, Request::KeptSwap { secret: &secret, replaces: Replaces::Copy(&v1), blob: b"b2" });
    rig.send(b, Request::KeptSwap { secret: &secret, replaces: Replaces::Nothing, blob: b"b2" });
    assert_eq!(rig.take(b), [refused(RequestKind::KeptSwap, Refusal::Changed, 0), refused(RequestKind::KeptSwap, Refusal::Changed, 0)]);
    let a2 = hash(b"a2");
    rig.send(b, Request::KeptSwap { secret: &secret, replaces: Replaces::Copy(&a2), blob: b"b3" });
    rig.send(b, Request::KeptGet);
    assert_eq!(rig.take(b), [Answer::Done(RequestKind::KeptSwap).encode(), Answer::Kept(Some(b"b3")).encode()]);
    rig.send(a, Request::KeptSwap { secret: &[2; SECRET_LEN], replaces: Replaces::Copy(&hash(b"b3")), blob: b"evil" });
    assert_eq!(rig.take(a), [Answer::Done(RequestKind::KeptSwap).encode(), refused(RequestKind::KeptSwap, Refusal::WrongSecret, 0)]);
}

#[test]
fn a_copy_turned_off_refuses_every_save_until_it_is_turned_on() {
    use crate::frame::Replaces;
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Group);
    let (b, _) = rig.member(Kind::Group);
    rig.take(a);
    let secret = [1; SECRET_LEN];
    rig.send(a, Request::KeptPut { secret: &secret, blob: b"v1" });
    rig.send(a, Request::KeptOff { secret: &secret, marker: &[3; 32], expected: None });
    assert_eq!(rig.take(a), [Answer::Done(RequestKind::KeptPut).encode(), Answer::Done(RequestKind::KeptOff).encode()]);
    rig.send(b, Request::KeptGet);
    // A device that missed it, old or new, saves nothing.
    rig.send(b, Request::KeptPut { secret: &secret, blob: b"stale" });
    rig.send(b, Request::KeptSwap { secret: &secret, replaces: Replaces::Nothing, blob: b"stale" });
    assert_eq!(
        rig.take(b),
        [Answer::Off(&[3; 32]).encode(), refused(RequestKind::KeptPut, Refusal::KeptOff, 0), refused(RequestKind::KeptSwap, Refusal::KeptOff, 0)]
    );
    assert!(rig.shell.store.contains_key(&Key::Off) && !rig.shell.store.contains_key(&Key::Kept));
    rig.send(b, Request::KeptSwap { secret: &secret, replaces: Replaces::Off(&[3; 32]), blob: b"on again" });
    rig.send(b, Request::KeptGet);
    assert_eq!(rig.take(b), [Answer::Done(RequestKind::KeptSwap).encode(), Answer::Kept(Some(b"on again")).encode()]);
    assert!(!rig.shell.store.contains_key(&Key::Off));
    rig.send(a, Request::KeptOff { secret: &secret, marker: &[4; 32], expected: None });
    rig.send(b, Request::KeptSwap { secret: &secret, replaces: Replaces::Off(&[3; 32]), blob: b"old retry" });
    assert_eq!(rig.take(b), [refused(RequestKind::KeptSwap, Refusal::KeptOff, 0)]);
    rig.send(a, Request::KeptDelete { secret: &secret });
    rig.take(a);
    assert!(rig.shell.store.is_empty(), "a delete takes the marker too");
}

#[test]
fn a_kept_copy_is_deleted_weeks_after_the_last_connection() {
    let mut rig = Rig::new();
    let lifetime = rig.limits.kept_lifetime_us;
    let (a, _) = rig.member(Kind::Group);
    rig.send(a, Request::KeptPut { secret: &[1; SECRET_LEN], blob: b"copy" });
    rig.leave(a);
    rig.wait(lifetime / 16);
    // A connection keeps it for another whole lifetime.
    let (b, _) = rig.member(Kind::Group);
    rig.leave(b);
    rig.wait(lifetime - 1);
    assert!(rig.shell.store.contains_key(&Key::Kept));
    rig.wait(1);
    assert!(rig.shell.store.is_empty());
    assert_eq!(rig.shell.alarm, None);
}

/// A device away for months still finds where its group went, and never the removed device waiting in
/// the old room.
#[test]
fn a_retired_rooms_handoff_outlives_a_kept_copy() {
    use crate::frame::Replaces;
    let mut rig = Rig::new();
    let (kept, retired) = (rig.limits.kept_lifetime_us, rig.limits.retired_lifetime_us);
    assert!(retired > 2 * kept);
    let secret = &[1; SECRET_LEN];
    let (a, _) = rig.member(Kind::Group);
    rig.send(a, Request::KeptPut { secret, blob: b"copy" });
    rig.send(a, Request::KeptSwap { secret, replaces: Replaces::Retire { keep: false }, blob: b"sealed" });
    rig.leave(a);
    rig.wait(2 * kept);
    let late = rig.join(Kind::Group);
    assert_eq!(rig.take(late).last(), Some(&Answer::Retired(b"sealed").encode()), "after two copy lifetimes");
    rig.leave(late);
    // Its lifetime starts again with that connection, and ends.
    rig.wait(retired - 1);
    assert_eq!(rig.shell.store[&Key::Retired], b"sealed");
    rig.wait(1);
    assert!(rig.shell.store.is_empty());
    assert_eq!(rig.shell.alarm, None);
}

#[test]
fn reconnecting_restores_a_missing_expiry_alarm() {
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Group);
    rig.send(a, Request::KeptOff { secret: &[1; SECRET_LEN], marker: &[3; 32], expected: None });
    rig.leave(a);
    rig.shell.alarm = None;
    rig.wait(DAY);
    let (b, _) = rig.member(Kind::Group);
    rig.leave(b);
    rig.wait(rig.limits.kept_lifetime_us);
    assert!(rig.shell.store.is_empty());
}

#[test]
fn a_kept_copy_stays_while_a_member_is_connected() {
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Group);
    rig.send(a, Request::KeptPut { secret: &[1; SECRET_LEN], blob: b"copy" });
    rig.wait(3 * rig.limits.kept_lifetime_us);
    assert!(rig.shell.store.contains_key(&Key::Kept));
    rig.leave(a);
    rig.wait(rig.limits.kept_lifetime_us);
    assert!(rig.shell.store.is_empty());
}

#[test]
fn a_kept_copy_keeps_its_room_a_group() {
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Group);
    rig.send(a, Request::KeptPut { secret: &[1; SECRET_LEN], blob: b"copy" });
    rig.leave(a);
    assert_eq!(rig.refused(Kind::Jam), Refusal::WrongKind);
    rig.wait(DAY);
    rig.member(Kind::Group);
}

#[test]
fn kept_requests_outside_a_group_room_close_the_connection() {
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Jam);
    let (b, _) = rig.member(Kind::Jam);
    rig.send(b, Request::KeptGet);
    assert_eq!(rig.shell.closed.get(&b), Some(&Refusal::BadRequest));
    assert_eq!(rig.take(a), [joined(2), left(2)]);
    assert!(rig.shell.store.is_empty());
}

#[test]
fn malformed_frames_and_text_close_the_connection() {
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Group);
    let (b, _) = rig.member(Kind::Group);
    let (c, _) = rig.member(Kind::Group);
    rig.take(a);
    run(rig.room().frame(b, &[0x03, 1, 2]));
    rig.room().text(c);
    assert_eq!((rig.shell.closed.get(&b), rig.shell.closed.get(&c)), (Some(&Refusal::BadRequest), Some(&Refusal::BadRequest)));
    assert_eq!(rig.take(a), [left(2), left(3)]);
    // The shell hears of the close later: nothing more is announced, and nothing reaches the closed ones.
    rig.leave(b);
    rig.send(a, Request::SendAll(b"x"));
    assert!(rig.take(a).is_empty());
}

#[test]
fn opening_rooms_is_limited_per_address_but_joining_is_not() {
    let mut rig = Rig::new();
    rig.shell.rooms_allowed = Some(1);
    rig.member(Kind::Group);
    rig.member(Kind::Group);

    let mut rig = Rig::new();
    rig.shell.rooms_allowed = Some(0);
    assert_eq!(rig.refused(Kind::Jam), Refusal::TooManyRooms);
    assert!(rig.shell.counts.contains(&Count::Refused(Refusal::TooManyRooms)));
}

#[test]
fn a_broken_store_refuses_without_losing_members() {
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Group);
    rig.shell.store_broken = true;
    assert_eq!(rig.refused(Kind::Group), Refusal::Unavailable);
    rig.send(a, Request::KeptGet);
    assert_eq!(rig.take(a), [refused(RequestKind::KeptGet, Refusal::Unavailable, 0)]);
    assert_eq!(rig.shell.closed.get(&a), None);
}

/// On a server with an auth key a stranger opens nothing and stores nothing; a jam's guest gets in while the
/// host is there.
#[test]
fn without_the_auth_key_only_a_running_jam_lets_a_guest_in() {
    for kind in [Kind::Group, Kind::Meeting, Kind::Jam] {
        let mut rig = Rig::new();
        rig.ours = false;
        assert_eq!(rig.refused(kind), Refusal::AuthRequired, "{kind:?}");
        assert!(rig.shell.writes.is_empty() && rig.shell.store.is_empty());
        rig.ours = true;
        let (host, _) = rig.member(kind);
        rig.ours = false;
        if kind != Kind::Jam {
            assert_eq!(rig.refused(kind), Refusal::AuthRequired, "{kind:?}");
            continue;
        }
        let (guest, welcome) = rig.member(kind);
        assert_eq!(rig.take(host), [joined(welcome.you)]);
        rig.leave(host);
        rig.leave(guest);
        assert_eq!(rig.refused(kind), Refusal::AuthRequired, "the jam is over");
    }
}

#[test]
fn connect_requests_are_read_or_refused() {
    let name = "A".repeat(43);
    let path = format!("/room/{name}");
    let plus = format!("/room/{}", "+".repeat(43));
    let path = path.as_str();
    assert_eq!(parse_connect(path, Some("kind=meeting&v=3")), Some(Ok(Connect { name: &name, kind: Kind::Meeting, auth: None })));
    assert_eq!(parse_connect(path, Some("kind=group&v=3")), Some(Ok(Connect { name: &name, kind: Kind::Group, auth: None })));
    assert_eq!(parse_connect(path, Some("v=3&kind=jam&auth=abc")), Some(Ok(Connect { name: &name, kind: Kind::Jam, auth: Some("abc") })));
    for (path, query, refusal) in [
        (path, Some("v=2&kind=group"), Refusal::VersionUnsupported),
        (path, Some("v=2&max_v=3&kind=group"), Refusal::VersionUnsupported),
        (path, Some("v=4&kind=jam"), Refusal::VersionUnsupported),
        (path, Some("kind=jam"), Refusal::VersionUnsupported),
        (path, None, Refusal::VersionUnsupported),
        (path, Some("v=3&kind=party"), Refusal::BadRequest),
        (path, Some("v=3"), Refusal::BadRequest),
        ("/room/short", Some("v=3&kind=jam"), Refusal::BadRequest),
        (&plus, Some("v=3&kind=jam"), Refusal::BadRequest),
    ] {
        assert_eq!(parse_connect(path, query), Some(Err(refusal)), "{path} {query:?}");
    }
    assert_eq!(parse_connect("/jam", None), None);
}

#[test]
fn refusal_codes_read_back() {
    for refusal in Refusal::ALL {
        assert_eq!(Refusal::from_code(refusal.code()), Some(refusal));
    }
    assert_eq!((Refusal::BadRequest.code(), Refusal::NoMember.code()), (4000, 4011));
}

#[test]
fn asset_links_name_the_apps_and_only_well_formed_fingerprints() {
    let good = ["ab"; 32].join(":");
    let json = asset_links(&[], &setting_list(&format!("{good}, {good}"))).unwrap();
    assert!(json.contains("\"package_name\":\"dev.nori.music\""), "{json}");
    assert_eq!(json.matches(&good.to_ascii_uppercase()).count(), 2, "{json}");
    let json = asset_links(&setting_list("dev.nori.music, dev.nori.music.nightly"), std::slice::from_ref(&good)).unwrap();
    let names: Vec<_> = json.split("\"package_name\":\"").skip(1).map(|rest| rest.split('"').next().unwrap()).collect();
    assert_eq!(names, ["dev.nori.music", "dev.nori.music.nightly"], "{json}");
    assert_eq!(json.matches(&good.to_ascii_uppercase()).count(), 2, "each app with the key: {json}");
    for bad in ["", "ab:cd", &format!("{}:\"x", ["ab"; 31].join(":"))] {
        assert_eq!(asset_links(&[], &setting_list(bad)), None, "{bad}");
    }
    for bad in ["dev.nori\"", "dev..nori", "1dev.nori"] {
        assert_eq!(asset_links(&[bad.to_string()], std::slice::from_ref(&good)), None, "{bad}");
    }
}

#[test]
fn retirement_reaches_every_connection_and_survives_old_writes() {
    use crate::frame::Replaces;
    let mut rig = Rig::new();
    let (a, _) = rig.member(Kind::Group);
    let (b, _) = rig.member(Kind::Group);
    rig.take(a);
    let secret = &[1; SECRET_LEN];
    rig.send(a, Request::KeptPut { secret, blob: b"old" });
    rig.take(a);
    let retire = |secret, blob| Request::KeptSwap { secret, replaces: Replaces::Retire { keep: false }, blob };
    rig.send(b, retire(&[2; SECRET_LEN], b"bad"));
    assert_eq!(rig.take(b), [refused(RequestKind::KeptSwap, Refusal::WrongSecret, 0)]);
    rig.send(b, retire(secret, b"sealed"));
    let reply = Answer::Retired(b"sealed").encode();
    assert_eq!(rig.take(a), std::slice::from_ref(&reply));
    assert_eq!(rig.take(b), std::slice::from_ref(&reply));
    rig.send(a, retire(secret, b"other"));
    rig.send(b, Request::KeptDelete { secret });
    assert!(!rig.shell.store.contains_key(&Key::Kept));
    let c = rig.join(Kind::Group);
    assert_eq!(&rig.take(c)[1..], &[reply]);
    rig.send(c, Request::KeptPut { secret, blob: b"old" });
    assert_eq!(rig.shell.store[&Key::Retired], b"sealed");
}

/// Anyone can write the fragment the two link pages read, so they never write it as HTML, and what they
/// show stays in the browser: they fetch nothing and send nothing.
#[test]
fn the_link_pages_fetch_nothing_and_write_the_fragment_as_text() {
    for page in [INVITE_PAGE, SHARE_PAGE] {
        for banned in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "eval(",
            "fetch(",
            "XMLHttpRequest",
            "sendBeacon",
            "WebSocket",
            " src=",
            "<link",
            "<img",
            "@import",
            "url(",
        ] {
            assert!(!page.contains(banned), "a link page uses {banned}");
        }
    }
    assert!(INVITE_PAGE_POLICY.starts_with("default-src 'none'"));
}
