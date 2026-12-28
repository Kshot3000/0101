//! Checks that a confined program cannot get around its limits with a few special calls
//! to the system.
//!
//! This is here because these calls take unsafe code. It has no test harness, because
//! that has threads of its own.

fn main() {
    #[cfg(unix)]
    unix::main();
    #[cfg(windows)]
    windows::main();
}

#[cfg(unix)]
mod unix {
    use std::{
        env,
        fs::File,
        io::{self, Error, Read},
        os::{
            fd::{FromRawFd, OwnedFd},
            unix::process::CommandExt,
        },
        path::Path,
        process::{Command, Stdio},
        ptr, thread,
    };

    use zero1_node::{Confined, confine};

    /// Whatever it typed into the terminal it was started from would run there once it
    /// ends, without any limits.
    const TYPE: &str = "type";
    /// A copy of itself could stay when the owner stops the program.
    const COPY: &str = "copy itself";
    /// Other programs share memory in this way, for example with what draws the screen.
    const SHARE: &str = "use the memory of others";
    #[cfg(target_os = "linux")]
    const STOP: &str = "stop other programs";

    pub fn main() {
        let arguments: Vec<String> = env::args().collect();
        if arguments.get(1).map(String::as_str) == Some("inside") {
            return inside(Path::new(&arguments[2]), &arguments[3], &arguments[4]);
        }
        let folder = tempfile::TempDir::new().unwrap();
        // SAFETY: this only makes a new piece of memory.
        let memory = unsafe { libc::shmget(libc::IPC_PRIVATE, 4096, 0o600) };
        // Some systems allow some of this to nobody.
        println!("without limits, it can {}", run(folder.path(), false, memory).trim());
        let said = run(folder.path(), true, memory);
        // SAFETY: this removes only what was made above.
        unsafe { libc::shmctl(memory, libc::IPC_RMID, ptr::null_mut()) };
        assert_eq!(said.trim(), "[]");
    }

    /// Runs this program in a terminal of its own and returns what it can do.
    fn run(folder: &Path, is_confined: bool, memory: i32) -> String {
        let (mut ours, mut its) = (0, 0);
        // SAFETY: both numbers can be written to, and the rest may be missing.
        let result = unsafe {
            libc::openpty(&mut ours, &mut its, ptr::null_mut(), ptr::null_mut(), ptr::null_mut())
        };
        assert_eq!(result, 0, "{}", Error::last_os_error());
        // SAFETY: they were opened for us.
        let (ours, its) = unsafe { (OwnedFd::from_raw_fd(ours), OwnedFd::from_raw_fd(its)) };
        // The terminal shows what is typed. On macOS, a program cannot end before someone
        // has read that.
        thread::spawn(move || io::copy(&mut File::from(ours), &mut io::sink()));
        let mut command = Command::new(env::current_exe().unwrap());
        command.arg("inside").arg(folder).arg(if is_confined { "yes" } else { "no" });
        command.arg(memory.to_string()).stdin(its).stdout(Stdio::piped());
        // SAFETY: these calls are allowed between the start and the new program.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let mut said = String::new();
        child.stdout.take().unwrap().read_to_string(&mut said).unwrap();
        assert!(child.wait().unwrap().success(), "{said}");
        said
    }

    fn inside(folder: &Path, is_confined: &str, memory: &str) {
        if is_confined == "yes" && confine(folder, "--folder").unwrap() == Confined::No {
            // Some unusual system.
            println!("[]");
            return;
        }
        let mut can = Vec::new();
        // SAFETY: it reads one letter, which is there.
        if unsafe { libc::ioctl(0, libc::TIOCSTI as _, c"x".as_ptr()) } == 0 {
            can.push(TYPE);
        }
        // SAFETY: the copy ends at once.
        match unsafe { libc::fork() } {
            // SAFETY: this ends the copy without anything else.
            0 => unsafe { libc::_exit(0) },
            1.. => can.push(COPY),
            _ => {}
        }
        // SAFETY: the system picks a free place, and nobody uses it.
        if unsafe { libc::shmat(memory.parse().unwrap(), ptr::null(), 0) } as isize != -1 {
            can.push(SHARE);
        }
        #[cfg(target_os = "linux")]
        {
            // SAFETY: the signal 0 only asks whether another one would be allowed.
            let result = unsafe { libc::syscall(libc::SYS_tkill, libc::getppid(), 0) };
            if result == 0 {
                can.push(STOP);
            }
        }
        // It can still have threads.
        thread::spawn(|| {}).join().unwrap();
        println!("{can:?}");
    }
}

#[cfg(windows)]
mod windows {
    use std::{
        env,
        io::Error,
        os::windows::{ffi::OsStrExt, process::CommandExt},
        path::Path,
        process::{self, Command},
        ptr,
    };

    use windows_sys::Win32::{
        Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING},
        System::{
            Console::{
                ATTACH_PARENT_PROCESS, AttachConsole, INPUT_RECORD, INPUT_RECORD_0, KEY_EVENT,
                KEY_EVENT_RECORD, KEY_EVENT_RECORD_0, WriteConsoleInputW,
            },
            Threading::{CREATE_NEW_CONSOLE, DETACHED_PROCESS},
        },
    };
    use zero1_confine::{Limits, limits, run};

    pub fn main() {
        let arguments: Vec<_> = env::args_os().skip(1).collect();
        let Some(step) = arguments.first().and_then(|step| step.to_str()) else {
            let folder = tempfile::TempDir::new_in(env::home_dir().unwrap()).unwrap();
            println!("without limits, it {}", start("free", folder.path()));
            let said = start("confined", folder.path());
            assert!(said.starts_with("cannot type") && said.ends_with("limited: true"));
            return;
        };
        let folder = Path::new(&arguments[1]);
        let last = ["type".into(), folder.into()];
        match step {
            // These have a console of their own, like someone who starts a node there.
            "free" => {
                let mut program = Command::new(env::current_exe().unwrap());
                program.args(last).creation_flags(DETACHED_PROCESS).status().unwrap();
            }
            "confined" => process::exit(run(folder, &last).unwrap()),
            _ => {
                let is_limited = limits(folder).unwrap() != Limits::None;
                println!("{}, limited: {is_limited}", type_there());
            }
        }
    }

    fn start(step: &str, folder: &Path) -> String {
        let mut command = Command::new(env::current_exe().unwrap());
        let output = command.arg(step).arg(folder).creation_flags(CREATE_NEW_CONSOLE).output();
        let output = output.unwrap();
        let said = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        println!("{step}: {said} {}", String::from_utf8_lossy(&output.stderr));
        assert!(output.status.success());
        said
    }

    /// Whatever it typed into the console of the program that started it would run there
    /// later, without any limits.
    fn type_there() -> String {
        let name: Vec<u16> = std::ffi::OsStr::new("CONIN$").encode_wide().chain([0]).collect();
        let key = KEY_EVENT_RECORD {
            bKeyDown: 1,
            wRepeatCount: 1,
            uChar: KEY_EVENT_RECORD_0 { UnicodeChar: b'x'.into() },
            ..Default::default()
        };
        let event =
            INPUT_RECORD { EventType: KEY_EVENT as u16, Event: INPUT_RECORD_0 { KeyEvent: key } };
        let mut count = 0;
        // SAFETY: the name ends with a zero, and there is one event.
        unsafe {
            if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
                return format!("cannot type, no console: {}", Error::last_os_error());
            }
            let input = CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            );
            if input == INVALID_HANDLE_VALUE {
                return format!("cannot type, no input: {}", Error::last_os_error());
            }
            if WriteConsoleInputW(input, &event, 1, &mut count) == 0 {
                return format!("cannot type: {}", Error::last_os_error());
            }
        }
        "can type".into()
    }
}
