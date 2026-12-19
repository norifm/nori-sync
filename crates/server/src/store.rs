//! A room's store and alarm, kept in a file named by the hash of the room's name while it holds anything.
//! The format: `NSR1`, then entries of a tag (a [`Key`]'s place in [`Key::ALL`], or 0xFF for the alarm),
//! a big-endian u32 length and the value.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use nori_sync_room::Key;

const MAGIC: &[u8] = b"NSR1";
const ALARM: u8 = 0xFF;

/// The hash of a room's name: rooms are known by it, never by the name.
pub type RoomKey = [u8; 32];

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Stored {
    pub values: HashMap<Key, Vec<u8>>,
    pub alarm: Option<i64>,
}

impl Stored {
    pub fn is_empty(&self) -> bool {
        self.values.is_empty() && self.alarm.is_none()
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        let mut entry = |tag: u8, value: &[u8]| {
            out.push(tag);
            out.extend_from_slice(&(value.len() as u32).to_be_bytes());
            out.extend_from_slice(value);
        };
        for (tag, key) in Key::ALL.iter().enumerate() {
            if let Some(value) = self.values.get(key) {
                entry(tag as u8, value);
            }
        }
        if let Some(at) = self.alarm {
            entry(ALARM, &at.to_be_bytes());
        }
        out
    }

    fn decode(bytes: &[u8]) -> Option<Stored> {
        let mut rest = bytes.strip_prefix(MAGIC)?;
        let mut stored = Stored::default();
        while let Some((&tag, after)) = rest.split_first() {
            let (len, after) = after.split_first_chunk::<4>()?;
            let (value, after) = after.split_at_checked(u32::from_be_bytes(*len) as usize)?;
            match tag {
                ALARM if stored.alarm.is_none() => stored.alarm = Some(i64::from_be_bytes(value.try_into().ok()?)),
                _ => {
                    let key = *Key::ALL.get(usize::from(tag))?;
                    if stored.values.insert(key, value.to_vec()).is_some() {
                        return None;
                    }
                }
            }
            rest = after;
        }
        // A truncated file can end exactly between entries. Never lose the write
        // secret by accepting just the first few entries as a complete room.
        stored.alarm?;
        let values = &stored.values;
        let valid = if let Some(opened) = values.get(&Key::Opened) {
            let joins = values.get(&Key::Joins);
            values.len() == 1 + usize::from(joins.is_some()) && opened.len() == 8 && joins.is_none_or(|j| j.len() == 4)
        } else {
            values.len() == 3
                && values.get(&Key::Seen)?.len() == 8
                && values.get(&Key::Secret)?.len() == 32
                && (values.contains_key(&Key::Kept) || values.contains_key(&Key::Retired) || matches!(values.get(&Key::Off)?.len(), 0 | 32))
        };
        valid.then_some(stored)
    }
}

/// The folder of room files.
pub struct Folder {
    path: PathBuf,
    unreadable: HashSet<RoomKey>,
}

impl Folder {
    pub fn open(path: &Path) -> io::Result<Folder> {
        fs::create_dir_all(path)?;
        Ok(Folder { path: path.to_path_buf(), unreadable: HashSet::new() })
    }

    fn file(&self, room: &RoomKey) -> PathBuf {
        let hex: String = room.iter().map(|b| format!("{b:02x}")).collect();
        self.path.join(format!("{hex}.room"))
    }

    /// Every room with a file. A file that does not read is reported and left alone.
    pub fn load_all(&mut self) -> io::Result<Vec<(RoomKey, Stored)>> {
        let mut rooms = Vec::new();
        for entry in fs::read_dir(&self.path)? {
            let path = entry?.path();
            let Some(room) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".room")).and_then(room_from_hex) else { continue };
            match fs::read(&path).ok().and_then(|b| Stored::decode(&b)) {
                Some(stored) => rooms.push((room, stored)),
                None => {
                    self.unreadable.insert(room);
                    eprintln!("nori-sync: unreadable room file, room unavailable until repaired and restarted");
                }
            }
        }
        Ok(rooms)
    }

    pub fn unavailable(&self, room: &RoomKey) -> bool {
        self.unreadable.contains(room)
    }

    /// Writes a room's file whole, or removes it when nothing is stored.
    pub fn write(&self, room: &RoomKey, stored: &Stored) -> io::Result<()> {
        let file = self.file(room);
        if stored.is_empty() {
            return match fs::remove_file(&file) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            };
        }
        let partial = file.with_extension("partial");
        fs::write(&partial, stored.encode())?;
        fs::rename(&partial, &file)
    }
}

fn room_from_hex(hex: &str) -> Option<RoomKey> {
    let bytes = hex.as_bytes();
    let mut room = [0; 32];
    (bytes.len() == 64).then_some(())?;
    for (i, pair) in bytes.chunks(2).enumerate() {
        room[i] = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(room)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_room_file_reads_back_and_goes_when_empty() {
        let dir = std::env::temp_dir().join(format!("nori-sync-store-{}", std::process::id()));
        let mut folder = Folder::open(&dir).unwrap();
        let room = [0xA5; 32];
        let stored = Stored { values: HashMap::from([(Key::Kept, vec![1, 2, 3]), (Key::Seen, vec![0; 8]), (Key::Secret, vec![1; 32])]), alarm: Some(-7) };
        folder.write(&room, &stored).unwrap();
        assert_eq!(folder.load_all().unwrap(), [(room, stored)]);
        folder.write(&room, &Stored::default()).unwrap();
        assert!(folder.load_all().unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_damaged_file_is_not_read() {
        let stored = Stored { values: HashMap::from([(Key::Kept, vec![9; 10]), (Key::Secret, vec![1; 32]), (Key::Seen, vec![0; 8])]), alarm: Some(12) };
        let bytes = stored.encode();
        assert_eq!(Stored::decode(&bytes), Some(stored));
        for end in 0..bytes.len() {
            assert_eq!(Stored::decode(&bytes[..end]), None);
        }
        assert_eq!(Stored::decode(b"NSR1\x09\0\0\0\0"), None);
    }

    #[test]
    fn a_meeting_room_reads_back_with_or_without_its_joins() {
        for values in [HashMap::from([(Key::Opened, vec![0; 8])]), HashMap::from([(Key::Opened, vec![0; 8]), (Key::Joins, vec![0, 0, 0, 3])])] {
            let stored = Stored { values, alarm: Some(5) };
            assert_eq!(Stored::decode(&stored.encode()), Some(stored));
        }
        let joins_alone = Stored { values: HashMap::from([(Key::Joins, vec![0, 0, 0, 3])]), alarm: Some(5) };
        assert_eq!(Stored::decode(&joins_alone.encode()), None);
    }
}
