//! Texts and descriptions in the form that Windows wants.

use std::{ffi::OsStr, io, os::windows::ffi::OsStrExt, ptr};

use windows_sys::{
    Win32::{
        Foundation::{HLOCAL, LocalFree},
        Security::{
            ACL,
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                ConvertStringSidToSidW, SDDL_REVISION_1,
            },
            GetSecurityDescriptorDacl, GetSecurityDescriptorSacl, PSECURITY_DESCRIPTOR, PSID,
        },
    },
    core::{BOOL, PWSTR},
};

/// Turns the answer of a call into a result. This has to come right after the call.
pub fn check(answer: BOOL) -> io::Result<()> {
    if answer == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Text that ends with a zero.
pub fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

/// Memory that Windows gave us and that we have to give back.
pub struct Given(HLOCAL);

impl Drop for Given {
    fn drop(&mut self) {
        // SAFETY: it came from a call that says to free it this way, and nothing
        // else frees it.
        unsafe { LocalFree(self.0) };
    }
}

impl Given {
    /// # Safety
    /// Windows must have allocated this, and said to free it with `LocalFree`.
    pub unsafe fn new(memory: HLOCAL) -> Self {
        Self(memory)
    }

    pub fn pointer(&self) -> HLOCAL {
        self.0
    }
}

/// Reads a text that Windows allocated, and gives its memory back.
///
/// # Safety
/// It must end with a zero, and be freed with `LocalFree`.
pub unsafe fn take_text(text: PWSTR) -> String {
    // SAFETY: the caller vouches for it.
    let _given = unsafe { Given::new(text.cast()) };
    let mut units = Vec::new();
    let mut at = text;
    // SAFETY: it ends with a zero, and we never read past that.
    unsafe {
        while *at != 0 {
            units.push(*at);
            at = at.add(1);
        }
    }
    String::from_utf16_lossy(&units)
}

/// The name of a user, a group or anything else that can have rights.
pub struct Name(Given);

impl Name {
    pub fn new(text: &str) -> io::Result<Self> {
        let mut name: PSID = ptr::null_mut();
        // SAFETY: the text ends with a zero, and `name` can be written to.
        check(unsafe { ConvertStringSidToSidW(wide(text).as_ptr(), &mut name) })?;
        // SAFETY: the documentation says so.
        Ok(Self(unsafe { Given::new(name) }))
    }

    pub fn pointer(&self) -> PSID {
        self.0.pointer()
    }
}

/// # Safety
/// It must point to a valid name.
pub unsafe fn text_of_name(name: PSID) -> io::Result<String> {
    let mut text = ptr::null_mut();
    // SAFETY: the caller vouches for the name, and `text` can be written to.
    check(unsafe { ConvertSidToStringSidW(name, &mut text) })?;
    // SAFETY: the documentation says so.
    Ok(unsafe { take_text(text) })
}

/// Who may do what with an object.
pub struct Rights(Given);

impl Rights {
    /// Reads the text form that Windows has for this.
    pub fn new(text: &str) -> io::Result<Self> {
        let mut rights: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: the text ends with a zero, `rights` can be written to, and nobody
        // needs the size.
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide(text).as_ptr(),
                SDDL_REVISION_1,
                &mut rights,
                ptr::null_mut(),
            )
        })?;
        // SAFETY: the documentation says so.
        Ok(Self(unsafe { Given::new(rights) }))
    }

    pub fn pointer(&self) -> PSECURITY_DESCRIPTOR {
        self.0.pointer()
    }

    /// The list of who may do what. It is valid as long as `self`.
    pub fn list(&self) -> io::Result<*mut ACL> {
        let (mut is_present, mut is_default, mut list) = (0, 0, ptr::null_mut());
        // SAFETY: `self` holds valid rights, and the rest can be written to.
        check(unsafe {
            GetSecurityDescriptorDacl(self.pointer(), &mut is_present, &mut list, &mut is_default)
        })?;
        Ok(list)
    }

    /// The mark for low integrity. It is valid as long as `self`.
    pub fn mark(&self) -> io::Result<*mut ACL> {
        let (mut is_present, mut is_default, mut mark) = (0, 0, ptr::null_mut());
        // SAFETY: `self` holds valid rights, and the rest can be written to.
        check(unsafe {
            GetSecurityDescriptorSacl(self.pointer(), &mut is_present, &mut mark, &mut is_default)
        })?;
        Ok(mark)
    }
}
