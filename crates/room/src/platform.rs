//! What a room needs from the shell it runs in: one room's connections, its store and alarm, the clock.

use crate::{Member, Refusal};

/// What a room keeps in its store. Nothing else is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    /// A group room's kept copy.
    Kept,
    /// The SHA-256 of the kept copy's write secret.
    Secret,
    /// When a member last connected to a group room that holds a kept copy, µs, big-endian.
    Seen,
    /// When a meeting room opened, µs, big-endian.
    Opened,
    /// The 32-byte marker for the opt-out a re-enable must name.
    Off,
    /// A sealed handoff to a new group. The old room can no longer be used.
    Retired,
    /// The connections a meeting room admitted, u32, big-endian.
    Joins,
}

impl Key {
    pub const ALL: [Key; 7] = [Key::Kept, Key::Secret, Key::Seen, Key::Opened, Key::Off, Key::Retired, Key::Joins];
    /// What a group room's kept copy leaves in the store.
    pub const COPY: [Key; 5] = [Key::Kept, Key::Secret, Key::Seen, Key::Off, Key::Retired];

    pub fn name(self) -> &'static str {
        match self {
            Key::Kept => "kept",
            Key::Secret => "secret",
            Key::Seen => "seen",
            Key::Opened => "opened",
            Key::Off => "off",
            Key::Retired => "retired",
            Key::Joins => "joins",
        }
    }
}

/// How a store update affects the room's one alarm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alarm {
    Keep,
    At(i64),
    Clear,
}

/// The store could not be read or written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unavailable;

/// An event the operator counts. Never anything that names a room or a member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Count {
    Joined,
    Left,
    RoomOpened,
    /// A message delivered, to one member or to all.
    Message,
    Refused(Refusal),
}

/// One room as its shell holds it. A connection is in [`Platform::connections`] from the moment the shell
/// accepts it until the shell learns it closed; its [`Member`] is what the room set on it.
#[allow(async_fn_in_trait)]
pub trait Platform {
    type Conn: Copy + Eq + core::fmt::Debug;

    /// The server's clock, µs since the epoch.
    fn now_us(&self) -> i64;
    fn connections(&self) -> Vec<Self::Conn>;
    fn member(&self, conn: Self::Conn) -> Option<Member>;
    fn set_member(&mut self, conn: Self::Conn, member: &Member);
    fn send(&mut self, conn: Self::Conn, frame: &[u8]);
    /// Closes a connection with a refusal's code and name.
    fn close(&mut self, conn: Self::Conn, refusal: Refusal);
    fn count(&mut self, what: Count);

    async fn load(&mut self, key: Key) -> Result<Option<Vec<u8>>, Unavailable>;
    async fn alarm_at_us(&mut self) -> Result<Option<i64>, Unavailable>;

    /// Apply the values and the alarm together. When it rings, the shell calls [`crate::Room::alarm`].
    async fn commit(&mut self, put: &[(Key, &[u8])], erase: &[Key], alarm: Alarm) -> Result<(), Unavailable>;
    /// Whether the network address `address` may open one more room now.
    async fn may_open_room(&mut self, address: &str) -> bool;
}
