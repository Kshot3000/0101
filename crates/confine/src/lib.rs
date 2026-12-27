//! Starts this program again on Windows, with almost no rights.
//!
//! The parts, all of which Windows has had since version 8:
//!
//! - A restricted token. For each file, key or other object, Windows then asks twice:
//!   whether the user may use it, and whether a short list of names may. On that list
//!   are a name that only the folder of the node knows, and those that stand for
//!   what every program may use, such as the network and the libraries of Windows. The
//!   user is not on it, and so the user's files are out of reach. Only while the program
//!   starts, its first thread may also read what is open to all users.
//! - Low integrity. Whatever is not marked as low can't be changed, even if
//!   everyone may do so, and other programs can't be looked into.
//! - A desktop of its own, which nobody sees. On the real one, a program could watch
//!   the screen and the keyboard.
//! - A job, which can hold only one program, and which ends with the first one.
//!
//! On other systems, this crate is empty.
#![cfg(windows)]

mod folder;
mod launch;
mod memory;

use std::{ffi::OsString, io, path::Path};

/// What this program can still do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limits {
    /// Everything that its user can. [`run`] did not start it, or not for this folder.
    None,
    /// It can also read what is open to all users of the computer, which on other
    /// disks may be everything. This version of Windows could not start it otherwise.
    Most,
    /// It can use only the folder, the network and parts of Windows.
    All,
}

/// Tells how this program is limited to `folder`. If it is, this also gives up what it
/// needed only to start, so this has to come before other threads start.
pub fn limits(folder: &Path) -> io::Result<Limits> {
    let Some(name) = folder::name(folder)? else { return Ok(Limits::None) };
    let list = launch::list()?;
    if !list.contains(&name) {
        return Ok(Limits::None);
    }
    launch::settle()?;
    let can_read_more = list.iter().any(|name| name == launch::USERS);
    Ok(if can_read_more { Limits::Most } else { Limits::All })
}

/// Starts this program again with these `arguments`, so that it can use only
/// `folder` and the network, and returns its exit code when it has ended. What it
/// reads and prints goes through this program.
pub fn run(folder: &Path, arguments: &[OsString]) -> io::Result<i32> {
    let name = folder::prepare(folder)?;
    launch::run(folder, &name, arguments)
}
