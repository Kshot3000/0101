//! Starts this program again with almost no rights.

use std::{
    env,
    ffi::{OsStr, OsString, c_void},
    io::{self, Read, Write},
    mem::size_of,
    net::{TcpListener, TcpStream, ToSocketAddrs, UdpSocket},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr, thread,
};

use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
use windows_sys::Win32::{
    Foundation::{
        GENERIC_ALL, HANDLE, HANDLE_FLAG_INHERIT, STATUS_ACCESS_DENIED, STATUS_DLL_INIT_FAILED,
        STATUS_DLL_NOT_FOUND, SetHandleInformation, WAIT_FAILED,
    },
    Security::{
        CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, DuplicateTokenEx, GetTokenInformation,
        RevertToSelf, SECURITY_ATTRIBUTES, SID_AND_ATTRIBUTES, SecurityImpersonation,
        SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY, TOKEN_DEFAULT_DACL,
        TOKEN_DUPLICATE, TOKEN_GROUPS, TOKEN_IMPERSONATE, TOKEN_INFORMATION_CLASS,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER, TokenDefaultDacl, TokenImpersonation,
        TokenIntegrityLevel, TokenRestrictedSids, TokenUser,
    },
    System::{
        Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory},
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
            JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        },
        StationsAndDesktops::{
            CloseDesktop, CloseWindowStation, CreateDesktopW, CreateWindowStationW,
            GetProcessWindowStation, GetUserObjectInformationW, HDESK, HWINSTA,
            SetProcessWindowStation, UOI_NAME,
        },
        SystemServices::SE_GROUP_INTEGRITY,
        Threading::{
            CREATE_SUSPENDED, CreateProcessAsUserW, DETACHED_PROCESS,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
            GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
            LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcessToken,
            PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            PROCESS_BASIC_INFORMATION, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
            STARTUPINFOEXW, SetThreadToken, TerminateProcess, UpdateProcThreadAttribute,
            WaitForSingleObject,
        },
        WindowsProgramming::PROCESS_CREATION_CHILD_PROCESS_RESTRICTED,
    },
};

use crate::memory::{Name, Rights, check, text_of_name, wide};

/// Everyone: the network, random numbers and the libraries that most programs share.
const EVERYONE: &str = "S-1-1-0";
/// Restricted programs: the desktop that they get here.
const RESTRICTED: &str = "S-1-5-12";
/// The users of this computer: the rest of Windows, but also other disks, which are
/// often open to all of them. A program should need this only to start.
pub const USERS: &str = "S-1-5-32-545";
const LOW_INTEGRITY: &str = "S-1-16-4096";

/// Gives up what this program needed only to start. This has to come before other
/// threads start. Those would never have had it.
pub fn settle() -> io::Result<()> {
    // The parts of Windows that connect to others and look up names are loaded when
    // they are first used, which would be too late.
    let listener = TcpListener::bind("127.0.0.1:0")?;
    TcpStream::connect(listener.local_addr()?)?;
    UdpSocket::bind("127.0.0.1:0")?;
    let _ = "localhost:1".to_socket_addrs()?.next();
    // SAFETY: this changes only which rights this thread has.
    check(unsafe { RevertToSelf() })
}

/// The names on the list of this program, which is empty if it is not restricted.
pub fn list() -> io::Result<Vec<String>> {
    let token = own_token()?;
    let answer = Answer::new(&token, TokenRestrictedSids)?;
    let groups = answer.0.as_ptr().cast::<TOKEN_GROUPS>();
    // SAFETY: Windows filled this in, with as many groups as it says, and it is
    // aligned.
    let groups = unsafe {
        let first = (&raw const (*groups).Groups).cast::<SID_AND_ATTRIBUTES>();
        std::slice::from_raw_parts(first, (*groups).GroupCount as usize)
    };
    // SAFETY: the names are in the answer, which is still there.
    groups.iter().map(|group| unsafe { text_of_name(group.Sid) }).collect()
}

/// Exit codes of programs that Windows could not load.
const NOT_LOADED: [i32; 3] = [STATUS_DLL_NOT_FOUND, STATUS_DLL_INIT_FAILED, STATUS_ACCESS_DENIED];

/// See [`crate::run`].
pub fn run(folder: &Path, name: &str, arguments: &[OsString]) -> io::Result<i32> {
    let list = [name, EVERYONE, RESTRICTED, USERS];
    let ended = run_with(&list[..3], &list, folder, arguments)?;
    // How it starts depends on things in Windows that could change. If it can't, then
    // the second best is better than nothing. A stranger who got into the program
    // can't make it look like this, because it has said something by then.
    if NOT_LOADED.contains(&ended.code) && !ended.has_printed {
        return Ok(run_with(&list, &list, folder, arguments)?.code);
    }
    Ok(ended.code)
}

struct Ended {
    code: i32,
    has_printed: bool,
}

/// Runs this program inside. It may use what is on `list`, and its first thread, until
/// [`settle`], what is on `first`.
fn run_with(
    list: &[&str],
    first: &[&str],
    folder: &Path,
    arguments: &[OsString],
) -> io::Result<Ended> {
    let limit = |list| restricted_token(list).map_err(during("limiting its rights"));
    let token = limit(list)?;
    let first = for_thread(&limit(first)?).map_err(during("limiting its first thread"))?;
    let job = job().map_err(during("making a job"))?;
    let desktop = Desktop::new().map_err(during("making a desktop"))?;

    let (its_input, input) = io::pipe()?;
    let (output, its_output) = io::pipe()?;
    let (errors, its_errors) = io::pipe()?;
    let handles =
        [its_input.as_raw_handle(), its_output.as_raw_handle(), its_errors.as_raw_handle()];
    for handle in handles {
        // SAFETY: the pipes are open.
        check(unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) })?;
    }

    // It gets only these from us, and has a second reason not to start programs.
    let policy = PROCESS_CREATION_CHILD_PROCESS_RESTRICTED;
    let mut attributes = Attributes::new(2)?;
    // SAFETY: both stay until the program has started.
    unsafe {
        attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)?;
        attributes.set(PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, &policy)?;
    }

    let mut desktop_name = wide(&desktop.name);
    let mut start = STARTUPINFOEXW::default();
    start.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    start.StartupInfo.lpDesktop = desktop_name.as_mut_ptr();
    start.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    [start.StartupInfo.hStdInput, start.StartupInfo.hStdOutput, start.StartupInfo.hStdError] =
        handles;
    start.lpAttributeList = attributes.pointer();

    let program = env::current_exe()?;
    let mut line = command_line(program.as_os_str(), arguments);
    let mut started = PROCESS_INFORMATION::default();
    // SAFETY: all texts end with a zero, and everything that `start` points to is
    // still there.
    check(unsafe {
        CreateProcessAsUserW(
            token.as_raw_handle(),
            wide(&program).as_ptr(),
            line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            1,
            CREATE_SUSPENDED | DETACHED_PROCESS | EXTENDED_STARTUPINFO_PRESENT,
            ptr::null(),
            wide(folder).as_ptr(),
            &start.StartupInfo,
            &mut started,
        )
    })
    .map_err(during("starting"))?;
    // SAFETY: the program has started, so these are open, and nobody else has them.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(started.hProcess),
            OwnedHandle::from_raw_handle(started.hThread),
        )
    };
    // The program hasn't done anything yet.
    // SAFETY: all of these are open.
    let is_limited = unsafe {
        let is_held = AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle());
        check(is_held).and_then(|()| {
            load_alone(process.as_raw_handle())?;
            check(SetThreadToken(&thread.as_raw_handle(), first.as_raw_handle()))
        })
    };
    if let Err(error) = is_limited {
        // SAFETY: we started it, and it is open.
        unsafe { TerminateProcess(process.as_raw_handle(), 1) };
        return Err(during("limiting it")(error));
    }
    // SAFETY: it is open.
    if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
        // The end of the job ends the program.
        return Err(io::Error::last_os_error());
    }

    // Otherwise, reading would never end.
    drop((its_input, its_output, its_errors));
    // Nobody waits for this one, because it may read until this program ends.
    thread::spawn(move || copy(io::stdin(), input));
    let errors = thread::spawn(move || copy(errors, io::stderr()));
    let printed = copy(output, io::stdout());
    let complained = errors.join().unwrap_or(0);

    let mut code = 0;
    // SAFETY: the process is open, and `code` can be written to.
    unsafe {
        if WaitForSingleObject(process.as_raw_handle(), INFINITE) == WAIT_FAILED {
            return Err(io::Error::last_os_error());
        }
        check(GetExitCodeProcess(process.as_raw_handle(), &mut code))?;
    }
    Ok(Ended { code: code as i32, has_printed: printed + complained > 0 })
}

/// Makes the first thread of a new program load all libraries itself. Windows has
/// helpers for that, but they don't have the rights of the first thread.
///
/// # Safety
/// The process must have been started by us and not run yet.
unsafe fn load_alone(process: HANDLE) -> io::Result<()> {
    // Windows has no call for this, only a number among those that it gives each
    // program at the start. These are the places in 64-bit programs since 2017.
    const PARAMETERS: usize = 0x20;
    const HELPERS: usize = 0x40c;

    let mut about = PROCESS_BASIC_INFORMATION::default();
    // SAFETY: this is the type for this kind, and the size is right.
    let status = unsafe {
        NtQueryInformationProcess(
            process,
            ProcessBasicInformation,
            (&raw mut about).cast(),
            size_of_val(&about) as u32,
            ptr::null_mut(),
        )
    };
    if status < 0 {
        return Err(io::Error::other(format!("status {status:#x}")));
    }
    let (mut parameters, mut helpers) = (0_usize, 0_u32);
    let none = ptr::null_mut();
    // SAFETY: Windows checks the places in the other program, and those here have the
    // sizes that this says.
    unsafe {
        let place = about.PebBaseAddress.cast::<u8>().wrapping_add(PARAMETERS).cast();
        let size = size_of_val(&parameters);
        check(ReadProcessMemory(process, place, (&raw mut parameters).cast(), size, none))?;
        let place = (parameters + HELPERS) as *const c_void;
        let size = size_of_val(&helpers);
        check(ReadProcessMemory(process, place, (&raw mut helpers).cast(), size, none))?;
        if helpers != 0 {
            // It has been set already, or this is not the place. Then it may not start,
            // and `run` tries the second best.
            return Ok(());
        }
        helpers = 1;
        check(WriteProcessMemory(process, place, (&raw const helpers).cast(), size, none))
    }
}

/// Says what went wrong, because the reasons that Windows gives are short.
fn during(what: &str) -> impl Fn(io::Error) -> io::Error {
    move |error| io::Error::new(error.kind(), format!("{what} failed: {error}"))
}

/// Passes everything on at once, and counts it.
fn copy(mut from: impl Read, mut to: impl Write) -> u64 {
    let (mut buffer, mut count) = ([0; 4096], 0);
    while let Ok(length @ 1..) = from.read(&mut buffer) {
        // Its reader is gone, but the program must not wait for that one.
        let _ = to.write_all(&buffer[..length]).and_then(|()| to.flush());
        count += length as u64;
    }
    count
}

fn own_token() -> io::Result<OwnedHandle> {
    let rights = TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT;
    let mut token = ptr::null_mut();
    // SAFETY: `token` can be written to.
    check(unsafe { OpenProcessToken(GetCurrentProcess(), rights, &mut token) })?;
    // SAFETY: it was opened for us.
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

/// Rights that let a program use only what both the user and someone on this `list`
/// may use. The first on it is the name of the folder.
fn restricted_token(list: &[&str]) -> io::Result<OwnedHandle> {
    let own = own_token()?;
    let names = list.iter().map(|name| Name::new(name)).collect::<io::Result<Vec<_>>>()?;
    let name = list[0];
    let list: Vec<_> = names
        .iter()
        .map(|name| SID_AND_ATTRIBUTES { Sid: name.pointer(), Attributes: 0 })
        .collect();
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: the names in the list are still there, and `token` can be written to.
    check(unsafe {
        CreateRestrictedToken(
            own.as_raw_handle(),
            DISABLE_MAX_PRIVILEGE,
            0,
            ptr::null(),
            0,
            ptr::null(),
            list.len() as u32,
            list.as_ptr(),
            &mut token,
        )
    })?;
    // SAFETY: it was made for us.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };

    let low = Name::new(LOW_INTEGRITY)?;
    let label = SID_AND_ATTRIBUTES { Sid: low.pointer(), Attributes: SE_GROUP_INTEGRITY as u32 };
    let label = TOKEN_MANDATORY_LABEL { Label: label };
    // SAFETY: this is the type for this kind, and the name is still there.
    unsafe { set(&token, TokenIntegrityLevel, &label)? };

    // The program itself has to be able to use what it makes.
    let user = user()?;
    let rights = Rights::new(&format!("D:(A;;GA;;;{user})(A;;GA;;;SY)(A;;GA;;;{name})"))?;
    let default = TOKEN_DEFAULT_DACL { DefaultDacl: rights.list()? };
    // SAFETY: this is the type for this kind, and the rights are still there.
    unsafe { set(&token, TokenDefaultDacl, &default)? };
    Ok(token)
}

/// The same rights for a single thread.
fn for_thread(token: &OwnedHandle) -> io::Result<OwnedHandle> {
    let rights = TOKEN_QUERY | TOKEN_IMPERSONATE;
    let mut copy = ptr::null_mut();
    // SAFETY: the token is open, and `copy` can be written to.
    check(unsafe {
        DuplicateTokenEx(
            token.as_raw_handle(),
            rights,
            ptr::null(),
            SecurityImpersonation,
            TokenImpersonation,
            &mut copy,
        )
    })?;
    // SAFETY: it was made for us.
    Ok(unsafe { OwnedHandle::from_raw_handle(copy) })
}

/// # Safety
/// `T` has to be the type for this kind of information.
unsafe fn set<T>(token: &OwnedHandle, kind: TOKEN_INFORMATION_CLASS, value: &T) -> io::Result<()> {
    // SAFETY: the caller vouches for the type, and the size is right.
    check(unsafe {
        SetTokenInformation(
            token.as_raw_handle(),
            kind,
            ptr::from_ref(value).cast(),
            size_of::<T>() as u32,
        )
    })
}

/// What Windows says about a token, aligned for any of the types.
struct Answer(Vec<u64>);

impl Answer {
    fn new(token: &OwnedHandle, kind: TOKEN_INFORMATION_CLASS) -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: with no space, this only tells the size.
        unsafe {
            GetTokenInformation(token.as_raw_handle(), kind, ptr::null_mut(), 0, &mut size);
        }
        let mut answer = vec![0_u64; (size as usize).div_ceil(8).max(1)];
        let space = (answer.len() * 8) as u32;
        // SAFETY: there is as much space as this says.
        check(unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                kind,
                answer.as_mut_ptr().cast(),
                space,
                &mut size,
            )
        })?;
        Ok(Self(answer))
    }
}

/// The name of the user who runs this program.
fn user() -> io::Result<String> {
    let answer = Answer::new(&own_token()?, TokenUser)?;
    // SAFETY: this is the type for this kind, and the answer is aligned and still
    // there.
    unsafe { text_of_name((*answer.0.as_ptr().cast::<TOKEN_USER>()).User.Sid) }
}

/// A job for one program, which ends when this program does.
fn job() -> io::Result<OwnedHandle> {
    // SAFETY: it needs neither rights nor a name.
    let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: it was made for us.
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
        | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: this is the type for this kind, and the size is right.
    check(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            ptr::from_ref(&limits).cast(),
            size_of_val(&limits) as u32,
        )
    })?;
    Ok(job)
}

/// A desktop that nobody sees, in a place apart from the real one. It is there as
/// long as this.
struct Desktop {
    /// How the program finds it.
    name: String,
    desktop: HDESK,
    station: HWINSTA,
}

impl Desktop {
    fn new() -> io::Result<Self> {
        let user = user()?;
        // Several nodes of one user share the place.
        let rights =
            Rights::new(&format!("D:(A;;GA;;;{user})(A;;GA;;;{RESTRICTED})S:(ML;;NW;;;LW)"))?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: rights.pointer(),
            bInheritHandle: 0,
        };
        // SAFETY: Windows picks the name, and the rights are still there.
        let station = unsafe { CreateWindowStationW(ptr::null(), 0, GENERIC_ALL, &attributes) };
        if station.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut new = Self { name: String::new(), desktop: ptr::null_mut(), station };
        let name = "zero1-node";
        // A desktop is made in the place where this program is, so it goes there for
        // a moment. No other thread has a window yet.
        // SAFETY: all of these are open, the name ends with a zero, and the rights are
        // still there.
        unsafe {
            let before = GetProcessWindowStation();
            check(SetProcessWindowStation(station))?;
            new.desktop = CreateDesktopW(
                wide(name).as_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                GENERIC_ALL,
                &attributes,
            );
            let error = io::Error::last_os_error();
            check(SetProcessWindowStation(before))?;
            if new.desktop.is_null() {
                return Err(error);
            }
        }
        let mut place = [0_u16; 256];
        // SAFETY: there is as much space as this says.
        check(unsafe {
            GetUserObjectInformationW(
                station,
                UOI_NAME,
                place.as_mut_ptr().cast(),
                size_of_val(&place) as u32,
                ptr::null_mut(),
            )
        })?;
        let place = place.split(|&unit| unit == 0).next().unwrap_or_default();
        new.name = format!("{}\\{name}", String::from_utf16_lossy(place));
        Ok(new)
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        // SAFETY: both were opened by us, and nothing uses them any more.
        unsafe {
            if !self.desktop.is_null() {
                CloseDesktop(self.desktop);
            }
            CloseWindowStation(self.station);
        }
    }
}

/// More settings for a new program.
struct Attributes(Vec<u64>);

impl Attributes {
    fn new(count: u32) -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: with no space, this only tells the size.
        unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), count, 0, &mut size) };
        let mut space = vec![0_u64; size.div_ceil(8)];
        // SAFETY: there is as much space as it asked for.
        check(unsafe {
            InitializeProcThreadAttributeList(space.as_mut_ptr().cast(), count, 0, &mut size)
        })?;
        Ok(Self(space))
    }

    fn pointer(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }

    /// # Safety
    /// `T` has to be the type for this setting, and `value` has to stay until the
    /// program has started.
    unsafe fn set<T>(&mut self, setting: u32, value: &T) -> io::Result<()> {
        // SAFETY: the caller vouches for the value, and the size is right.
        check(unsafe {
            UpdateProcThreadAttribute(
                self.pointer(),
                0,
                setting as usize,
                ptr::from_ref(value).cast(),
                size_of::<T>(),
                ptr::null_mut(),
                ptr::null(),
            )
        })
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: `new` filled it in.
        unsafe { DeleteProcThreadAttributeList(self.pointer()) };
    }
}

/// Puts the arguments into one line, from which the program gets the same ones back.
/// The rules are Microsoft's: backslashes count only in front of a quote.
fn command_line(program: &OsStr, arguments: &[OsString]) -> Vec<u16> {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    let mut line = Vec::new();
    for argument in [program].into_iter().chain(arguments.iter().map(OsString::as_os_str)) {
        if !line.is_empty() {
            line.push(b' '.into());
        }
        line.push(QUOTE);
        let mut backslashes = 0;
        for unit in argument.encode_wide() {
            if unit == QUOTE {
                // Each of them twice, and one more for the quote.
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
            }
            backslashes = if unit == BACKSLASH { backslashes + 1 } else { 0 };
            line.push(unit);
        }
        line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
        line.push(QUOTE);
    }
    line.push(0);
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_keep_their_form() {
        let line = |arguments: &[&str]| {
            let arguments: Vec<_> = arguments.iter().map(OsString::from).collect();
            let line = command_line(OsStr::new(r"C:\a b\node.exe"), &arguments);
            String::from_utf16(line.strip_suffix(&[0]).unwrap()).unwrap()
        };
        assert_eq!(line(&[]), r#""C:\a b\node.exe""#);
        assert_eq!(line(&["", "a b"]), r#""C:\a b\node.exe" "" "a b""#);
        assert_eq!(line(&[r"C:\a\", r#"b\"c"#]), r#""C:\a b\node.exe" "C:\a\\" "b\\\"c""#);
    }

    #[test]
    fn an_ordinary_program_has_no_list() {
        assert!(list().unwrap().is_empty());
        assert!(user().unwrap().starts_with("S-1-5-"));
    }
}
