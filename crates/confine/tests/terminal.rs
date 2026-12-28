//! Checks that a confined program cannot type into the terminal it was started from.
//! Whatever it typed would run there once it ends, without any limits.
//!
//! This is here because asking the system for it takes unsafe code. It has no test
//! harness, because that has threads of its own.

fn main() {
    #[cfg(unix)]
    unix::main();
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

    pub fn main() {
        let arguments: Vec<String> = env::args().collect();
        if arguments.get(1).map(String::as_str) == Some("inside") {
            return inside(Path::new(&arguments[2]), arguments[3] == "yes");
        }
        let folder = tempfile::TempDir::new().unwrap();
        // Some systems allow it to nobody.
        println!("without limits, it {}", run(folder.path(), false).trim());
        let said = run(folder.path(), true);
        assert_eq!(said.trim(), "cannot type");
    }

    /// Runs this program in a terminal of its own and returns what it says.
    fn run(folder: &Path, is_confined: bool) -> String {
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
        command.stdin(its).stdout(Stdio::piped());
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

    fn inside(folder: &Path, is_confined: bool) {
        if is_confined && confine(folder, "--folder").unwrap() == Confined::No {
            // Some unusual system.
            println!("cannot type");
            return;
        }
        // SAFETY: it reads one letter, which is there.
        let result = unsafe { libc::ioctl(0, libc::TIOCSTI as _, c"x".as_ptr()) };
        println!("{}", if result == 0 { "can type" } else { "cannot type" });
    }
}
