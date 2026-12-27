//! Opens a folder to a name that only it knows.

use std::{fs, io, path::Path, ptr};

use windows_sys::Win32::{
    Foundation::ERROR_SUCCESS,
    Security::{
        ACL,
        Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, EXPLICIT_ACCESS_W, GRANT_ACCESS,
            GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE, SDDL_REVISION_1, SE_FILE_OBJECT,
            SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
        },
        DACL_SECURITY_INFORMATION, LABEL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    },
};

use crate::memory::{Given, Name, Rights, check, take_text, wide};

/// Names like this are for computers and their users. The next number is "0101", and
/// three random ones follow, so nobody else has this name.
const START: &str = "S-1-5-21-808529969-";

/// Reading, writing and deleting, but not changing who may do so.
const CHANGE: u32 = 0x0013_01ff;

/// The mark for low integrity, which files inside take over.
const MARK: &str = "(ML;OICI;NW;;;LW)";

/// The name that may use this `folder`, if it is ready.
///
/// A program inside can empty its folder and turn it into a link, for example to the
/// one with the wallet. If this followed the link, the next start would open that one.
pub fn name(folder: &Path) -> io::Result<Option<String>> {
    if fs::symlink_metadata(folder)?.is_symlink() {
        let folder = folder.display();
        return Err(io::Error::other(format!(
            "{folder} leads elsewhere. If you made this link, use the place that it leads to"
        )));
    }
    let rights = Current::of(folder)?.text()?;
    Ok(if rights.contains(MARK) { name_in(&rights) } else { None })
}

/// Finds the name in the text form of the rights. One that a folder further up gave
/// to all inside doesn't count.
fn name_in(rights: &str) -> Option<String> {
    let mut entries = rights.split(['(', ')']).map(|entry| entry.split(';').collect::<Vec<_>>());
    entries.find_map(|entry| match entry[..] {
        ["A", "OICI", _, _, _, name] if name.starts_with(START) => Some(name.into()),
        _ => None,
    })
}

/// Opens the `folder` to its name, unless that was done before.
pub fn prepare(folder: &Path) -> io::Result<String> {
    if let Some(name) = name(folder)? {
        return Ok(name);
    }
    // Windows would open what a link points to as well.
    let mut inside = Vec::new();
    list(folder, &mut inside)?;

    let mut random = [0; 12];
    getrandom::fill(&mut random).map_err(io::Error::other)?;
    let (numbers, _) = random.as_chunks::<4>();
    let numbers: Vec<_> =
        numbers.iter().map(|&number| u32::from_le_bytes(number).to_string()).collect();
    let name = format!("{START}{}", numbers.join("-"));

    // The mark of the folder comes last, because it says that all is done.
    open(folder, &Name::new(&name)?)?;
    let rights = Rights::new(&format!("S:{MARK}"))?;
    for path in inside.iter().map(AsRef::as_ref).chain([folder]) {
        set(path, LABEL_SECURITY_INFORMATION, ptr::null(), rights.mark()?)?;
    }
    Ok(name)
}

fn list(folder: &Path, found: &mut Vec<std::path::PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            let path = entry.path();
            return Err(io::Error::other(format!("{} leads elsewhere", path.display())));
        }
        if kind.is_dir() {
            list(&entry.path(), found)?;
        }
        found.push(entry.path());
    }
    Ok(())
}

/// Lets `name` use the `folder` and all in it, in addition to those who can already.
fn open(folder: &Path, name: &Name) -> io::Result<()> {
    let current = Current::of(folder)?;
    let entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: CHANGE,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: ptr::null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: name.pointer().cast(),
        },
    };
    let mut list = ptr::null_mut();
    // SAFETY: there is one entry, whose name is valid, `current` holds the old list,
    // and `list` can be written to.
    let error = unsafe { SetEntriesInAclW(1, &entry, current.list, &mut list) };
    if error != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    // SAFETY: the documentation says so.
    let _given = unsafe { Given::new(list.cast()) };
    set(folder, DACL_SECURITY_INFORMATION, list, ptr::null())
}

fn set(path: &Path, what: u32, list: *const ACL, mark: *const ACL) -> io::Result<()> {
    let nobody = ptr::null_mut();
    // SAFETY: the path ends with a zero, and the callers pass valid lists for what
    // they want to set.
    let error = unsafe {
        SetNamedSecurityInfoW(wide(path).as_ptr(), SE_FILE_OBJECT, what, nobody, nobody, list, mark)
    };
    if error == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(error as i32)) }
}

/// Who may use a file or folder now.
struct Current {
    all: Given,
    /// A part of `all`.
    list: *mut ACL,
}

/// The list of rights, and the mark.
const BOTH: u32 = DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION;

impl Current {
    fn of(path: &Path) -> io::Result<Self> {
        let (mut list, mut mark) = (ptr::null_mut(), ptr::null_mut());
        let mut all: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: the path ends with a zero, the rest can be written to, and nobody
        // needs the owner and the group.
        let error = unsafe {
            GetNamedSecurityInfoW(
                wide(path).as_ptr(),
                SE_FILE_OBJECT,
                BOTH,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut list,
                &mut mark,
                &mut all,
            )
        };
        if error != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        // SAFETY: the documentation says so.
        Ok(Self { all: unsafe { Given::new(all) }, list })
    }

    fn text(&self) -> io::Result<String> {
        let mut text = ptr::null_mut();
        // SAFETY: `all` is what Windows gave us, `text` can be written to, and nobody
        // needs the length.
        check(unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                self.all.pointer(),
                SDDL_REVISION_1,
                BOTH,
                &mut text,
                ptr::null_mut(),
            )
        })?;
        // SAFETY: the documentation says so.
        Ok(unsafe { take_text(text) })
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn a_folder_keeps_its_name() {
        let home = TempDir::new().unwrap();
        let folder = home.path().join("node");
        fs::create_dir_all(folder.join("inside")).unwrap();
        fs::write(folder.join("inside").join("old"), "").unwrap();
        assert_eq!(name(&folder).unwrap(), None);
        let first = prepare(&folder).unwrap();
        assert_eq!(prepare(&folder).unwrap(), first);
        assert_eq!(name(&folder).unwrap(), Some(first.clone()));
        assert_eq!(name(home.path()).unwrap(), None);
        // What was there before is open to it too, but has no name of its own.
        let old = folder.join("inside").join("old");
        assert!(Current::of(&old).unwrap().text().unwrap().contains(&first));
        assert_eq!(name(&folder.join("inside")).unwrap(), None);
    }

    /// Otherwise, a stranger inside could lead us to the user's files.
    #[test]
    fn links_are_not_followed() {
        let home = TempDir::new().unwrap();
        let [folder, other] = ["node", "other"].map(|name| home.path().join(name));
        fs::create_dir(&folder).unwrap();
        fs::create_dir(&other).unwrap();
        let mut command = Command::new("cmd");
        command.args(["/c", "mklink", "/J"]).arg(folder.join("link")).arg(&other);
        assert!(command.output().unwrap().status.success());
        assert!(prepare(&folder).unwrap_err().to_string().contains("leads elsewhere"));
        assert_eq!(name(&folder).unwrap(), None);
        // The folder itself may be one too.
        let link = folder.join("link");
        assert!(prepare(&link).unwrap_err().to_string().contains("leads elsewhere"));
        assert!(name(&link).is_err());
        assert!(!Current::of(&other).unwrap().text().unwrap().contains(START));
    }

    #[test]
    fn a_name_from_further_up_does_not_count() {
        let inherited = "D:AI(A;OICIID;0x1301ff;;;S-1-5-21-808529969-1-2-3)";
        let other = "(A;OICI;FA;;;S-1-5-21-1-2-3-1001)";
        assert_eq!(name_in(&format!("{inherited}{other}")), None);
        let own = "(A;OICI;0x1301ff;;;S-1-5-21-808529969-4-5-6)";
        let name = name_in(&format!("{inherited}{other}{own}S:AI{MARK}"));
        assert_eq!(name.as_deref(), Some("S-1-5-21-808529969-4-5-6"));
    }
}
