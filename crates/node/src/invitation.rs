//! How people start a test network and join that of someone else.
//!
//! A network is known by the time at which it was started. An invitation holds that
//! time, and often where one of its nodes is. People send it to each other as a short
//! text. The node's folder remembers it, so it is needed only once.

use std::{
    fmt,
    fs::{self, OpenOptions},
    io::{self, ErrorKind, Write},
    net::SocketAddr,
    path::Path,
    str::FromStr,
    time::{SystemTime, UNIX_EPOCH},
};

use thiserror::Error;
use zero1_consensus::genesis::{Genesis, GenesisError};

use crate::{book::can_be_called, control::read_small};

const FILE: &str = "network.txt";
const NEW_FILE: &str = "network.new";
/// A second line that says this in the folder of whoever started the network.
const STARTED_HERE: &str = "started here";
const START: &str = "0101-";
/// 2026-01-01. No network is older, so whoever types an earlier time made a mistake.
const EARLIEST_MS: u64 = 1_767_225_600_000;
/// How wrong the clock of this computer or that of the first node may be.
const CLOCK_ERROR_MS: u64 = 10 * 60 * 1_000;

/// Written as `0101-<time>`, or `0101-<time>@<address>:<port>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invitation {
    /// When the network started, in milliseconds since 1970.
    pub start_ms: u64,
    /// One of its nodes. Without it, a new node looks in the public address book.
    pub node: Option<SocketAddr>,
}

#[derive(Debug, Error)]
pub enum InvitationError {
    #[error(
        "this is not an invitation. One looks like 0101-1798750000000 or \
         0101-1798750000000@203.0.113.5:10102"
    )]
    Unreadable,
    #[error("this network starts only in the future. Check the clock of this computer")]
    TooEarly,
    #[error("the clock of this computer is wrong. It shows a time before 2026")]
    WrongClock,
    #[error("this computer is already part of the network {0}")]
    OtherNetwork(Invitation),
    #[error("cannot use {0}: {1}")]
    File(String, io::Error),
}

impl fmt::Display for Invitation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{START}{}", self.start_ms)?;
        self.node.map_or(Ok(()), |node| write!(f, "@{node}"))
    }
}

impl FromStr for Invitation {
    type Err = InvitationError;

    fn from_str(text: &str) -> Result<Self, InvitationError> {
        // Copied texts often come with spaces or line breaks.
        let text: String = text.split_whitespace().collect();
        let read = || {
            let text = text.strip_prefix(START)?;
            let (start, node) = match text.split_once('@') {
                Some((start, node)) => {
                    (start, Some(node.parse().ok().filter(|node| can_be_called(*node))?))
                }
                None => (text, None),
            };
            let start_ms = start.parse().ok().filter(|start| *start >= EARLIEST_MS)?;
            Some(Self { start_ms, node })
        };
        read().ok_or(InvitationError::Unreadable)
    }
}

/// The test network that a node's folder belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Membership {
    pub invitation: Invitation,
    /// Whether this node started it. Then it also mines while it is alone.
    pub is_first: bool,
}

impl Membership {
    /// That of this folder, or of the test network for everyone, if there is one.
    pub fn read(folder: &Path) -> Result<Option<Self>, InvitationError> {
        let path = folder.join(FILE);
        match read_small(&path) {
            Ok(text) => {
                let mut lines = text.lines();
                let invitation = lines.next().unwrap_or_default().parse();
                let error = |_| io::Error::other("it does not name a network");
                let invitation = invitation
                    .map_err(|why| InvitationError::File(path.display().to_string(), error(why)))?;
                Ok(Some(Self { invitation, is_first: lines.next() == Some(STARTED_HERE) }))
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                Ok(Genesis::test_network().map(|genesis| {
                    let start_ms = genesis.block().header.timestamp_ms;
                    Self { invitation: Invitation { start_ms, node: None }, is_first: false }
                }))
            }
            Err(error) => Err(InvitationError::File(path.display().to_string(), error)),
        }
    }

    /// A new network that starts right now. The folder does not know of it until
    /// [`save`](Self::save).
    pub fn start(folder: &Path) -> Result<Self, InvitationError> {
        if let Some(known) = Self::read(folder)? {
            return Err(InvitationError::OtherNetwork(known.invitation));
        }
        let start_ms = now_ms();
        if start_ms < EARLIEST_MS {
            // Nobody could read the invitation.
            return Err(InvitationError::WrongClock);
        }
        Ok(Self { invitation: Invitation { start_ms, node: None }, is_first: true })
    }

    /// The network of someone else. To join it again changes only which of its nodes is
    /// asked first. Like [`start`](Self::start), this does not save anything.
    pub fn join(folder: &Path, invitation: Invitation) -> Result<Self, InvitationError> {
        if invitation.start_ms > now_ms() + CLOCK_ERROR_MS {
            return Err(InvitationError::TooEarly);
        }
        let known = Self::read(folder)?;
        let is_first = match known {
            Some(known) if known.invitation.start_ms != invitation.start_ms => {
                return Err(InvitationError::OtherNetwork(known.invitation));
            }
            Some(known) => known.is_first,
            None => false,
        };
        Ok(Self { invitation, is_first })
    }

    /// Remembers it in the folder. If a stranger got into the node and put a link in
    /// place of the file, this replaces the link and leaves alone where it leads.
    pub fn save(&self, folder: &Path) -> Result<(), InvitationError> {
        let path = folder.join(FILE);
        let mut text = format!("{}\n", self.invitation);
        if self.is_first {
            text += &format!("{STARTED_HERE}\n");
        }
        let save = || {
            fs::create_dir_all(folder)?;
            let new = folder.join(NEW_FILE);
            // One is left if the computer went off in the middle.
            match fs::remove_file(&new) {
                Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
                _ => {}
            }
            let mut file = OpenOptions::new().write(true).create_new(true).open(&new)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            fs::rename(new, &path)
        };
        save().map_err(|error| InvitationError::File(path.display().to_string(), error))
    }

    /// Fails only if someone has changed the file.
    pub fn genesis(&self) -> Result<Genesis, GenesisError> {
        Genesis::started_at(self.invitation.start_ms)
    }
}

fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn invitations_survive_being_copied() {
        for text in ["0101-1798750000000", "0101-1798750000000@203.0.113.5:10102"] {
            assert_eq!(text.parse::<Invitation>().unwrap().to_string(), text);
        }
        let text = " 0101-1798750000000@\n 203.0.113.5:10102 \n";
        let node = Some(([203, 0, 113, 5], 10_102).into());
        assert_eq!(text.parse::<Invitation>().unwrap().node, node);
        for text in [
            "",
            "0101-",
            "0101-5",
            "1798750000000",
            "0101-1798750000000@",
            "0101-1798750000000@0.0.0.0:1",
        ] {
            assert!(text.parse::<Invitation>().is_err(), "{text}");
        }
        let latest = format!("0101-{}", u64::MAX).parse::<Invitation>().unwrap();
        let folder = TempDir::new().unwrap();
        let result = Membership::join(folder.path(), latest);
        assert!(matches!(result, Err(InvitationError::TooEarly)));
    }

    #[test]
    fn a_folder_belongs_to_one_network() {
        let folders = [(); 2].map(|()| TempDir::new().unwrap());
        let [first, second] = folders.each_ref().map(|folder| folder.path().join("test"));
        assert_eq!(Membership::read(&first).unwrap(), None);
        // It may be asked twice, because the program starts itself again on some systems.
        Membership::start(&first).unwrap();
        let started = Membership::start(&first).unwrap();
        assert!(started.is_first && !first.exists());
        started.save(&first).unwrap();
        assert_eq!(Membership::read(&first).unwrap(), Some(started.clone()));
        assert!(Membership::start(&first).is_err());

        let node = Some(([203, 0, 113, 5], 10_102).into());
        let invitation = Invitation { node, ..started.invitation };
        let joined = Membership::join(&second, invitation).unwrap();
        assert!(!joined.is_first && !second.exists());
        joined.save(&second).unwrap();
        assert_eq!(Membership::read(&second).unwrap(), Some(joined.clone()));
        assert_eq!(joined.genesis(), started.genesis());
        let other = Invitation { start_ms: started.invitation.start_ms - 1, node: None };
        assert!(matches!(Membership::join(&second, other), Err(InvitationError::OtherNetwork(_))));
        for text in ["", "nonsense"] {
            fs::write(second.join(FILE), text).unwrap();
            assert!(matches!(Membership::read(&second), Err(InvitationError::File(..))));
        }
        fs::write(second.join(FILE), format!("0101-{}", u64::MAX)).unwrap();
        assert!(Membership::read(&second).unwrap().unwrap().genesis().is_err());
        // Whoever started it stays the first, also after asking for a certain node.
        let again = Membership::join(&first, invitation).unwrap();
        assert!(again.is_first);
        again.save(&first).unwrap();
        assert_eq!(Membership::read(&first).unwrap(), Some(again));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_place_of_the_file_is_not_followed() {
        let home = TempDir::new().unwrap();
        let (folder, other) = (home.path().join("test"), home.path().join("other"));
        fs::create_dir(&folder).unwrap();
        fs::write(&other, "mine").unwrap();
        for name in [FILE, NEW_FILE] {
            std::os::unix::fs::symlink(&other, folder.join(name)).unwrap();
        }
        assert!(matches!(Membership::read(&folder), Err(InvitationError::File(..))));
        let new = Invitation { start_ms: EARLIEST_MS, node: None };
        let new = Membership { invitation: new, is_first: false };
        new.save(&folder).unwrap();
        assert_eq!(Membership::read(&folder).unwrap(), Some(new));
        assert_eq!(fs::read_to_string(&other).unwrap(), "mine");
    }
}
