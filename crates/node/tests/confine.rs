//! Checks that a node really gives up what it says.
//!
//! This has no test harness, because that has threads of its own, and because the
//! program that gives up everything cannot be the one that checks it.

use std::{
    env, fs,
    io::ErrorKind,
    net::{TcpListener, TcpStream, ToSocketAddrs, UdpSocket},
    path::Path,
    process::Command,
};

use tempfile::TempDir;
use zero1_node::{Confined, confine};

fn main() {
    let mut arguments = env::args().skip(1);
    if arguments.next().as_deref() == Some("inside") {
        let paths: Vec<_> = arguments.collect();
        inside(Path::new(&paths[0]), Path::new(&paths[1]));
        return;
    }
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        assert_eq!(confine(&env::temp_dir()), Ok(Confined::No));
        println!("nothing is limited on this system yet");
        return;
    }

    // On macOS, only the files of people are out of reach, not all others.
    let home = TempDir::new_in(env::home_dir().unwrap()).unwrap();
    let own = home.path().join("own");
    fs::create_dir(&own).unwrap();
    fs::write(own.join("old"), "mine").unwrap();
    fs::write(home.path().join("wallet"), "secret").unwrap();
    #[cfg(unix)]
    let _listener = std::os::unix::net::UnixListener::bind(home.path().join("socket")).unwrap();
    let program = env::current_exe().unwrap();
    let inside = Command::new(program).arg("inside").arg(&own).arg(home.path()).status().unwrap();
    assert!(inside.success());
    assert_eq!(fs::read_to_string(home.path().join("wallet")).unwrap(), "secret");
    assert_eq!(fs::read_to_string(own.join("new")).unwrap(), "yes");
    println!("a confined program can do only what it should");
}

fn inside(own: &Path, home: &Path) {
    let confined = confine(own).unwrap();
    println!("{confined:?}");
    if confined == Confined::No {
        // Some old or unusual Linux.
        fs::write(own.join("new"), "yes").unwrap();
        return;
    }
    // What a node needs still works, also in threads that start later.
    let folder = own.to_owned();
    let thread = std::thread::spawn(move || {
        assert_eq!(fs::read_to_string(folder.join("old")).unwrap(), "mine");
        fs::write(folder.join("draft"), "yes").unwrap();
        fs::rename(folder.join("draft"), folder.join("new")).unwrap();
        fs::remove_file(folder.join("old")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        UdpSocket::bind("0.0.0.0:0").unwrap();
        assert!("localhost:1".to_socket_addrs().unwrap().next().is_some());
    });
    thread.join().unwrap();

    let refused = |what: &str, error: Option<std::io::Error>| {
        let error = error.unwrap_or_else(|| panic!("it should not {what}"));
        assert_eq!(error.kind(), ErrorKind::PermissionDenied, "{what}: {error}");
    };
    let wallet = home.join("wallet");
    refused("read other files", fs::read(&wallet).err());
    refused("list other folders", fs::read_dir(home).err());
    refused("change other files", fs::write(&wallet, "gone").err());
    refused("delete other files", fs::remove_file(&wallet).err());
    refused("make other files", fs::write(home.join("more"), "").err());
    refused("move its files elsewhere", fs::rename(own.join("new"), home.join("moved")).err());
    #[cfg(target_os = "linux")]
    {
        fs::read("/proc/self/cmdline").unwrap();
        // This one started us.
        let other = format!("/proc/{}/cmdline", std::os::unix::process::parent_id());
        refused("see what other programs do", fs::read(other).err());
    }
    refused("write to /tmp", fs::write("/tmp/zero1-should-not-exist", "").err());
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;
        refused("talk to other programs", UnixStream::connect(home.join("socket")).err());
    }
    refused("start programs", Command::new("/bin/sh").arg("-c").arg("true").status().err());
}
