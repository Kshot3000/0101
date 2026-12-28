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
    if !cfg!(any(target_os = "linux", target_os = "macos", windows)) {
        assert_eq!(confine(&env::temp_dir(), "--folder"), Ok(Confined::No));
        println!("nothing is limited on this system yet");
        return;
    }

    // On macOS and Windows, only the files of people are out of reach, not all others.
    let home = TempDir::new_in(env::home_dir().unwrap()).unwrap();
    let own = home.path().join("own");
    fs::create_dir(&own).unwrap();
    fs::write(own.join("old"), "mine").unwrap();
    fs::write(home.path().join("wallet"), "secret").unwrap();
    #[cfg(unix)]
    let _listener = std::os::unix::net::UnixListener::bind(home.path().join("socket")).unwrap();
    #[cfg(windows)]
    let _ = through_the_network(&home.path().join("wallet"));
    let program = env::current_exe().unwrap();
    let inside = Command::new(program).arg("inside").arg(&own).arg(home.path()).status().unwrap();
    assert!(inside.success(), "{inside}");
    assert_eq!(fs::read_to_string(home.path().join("wallet")).unwrap(), "secret");
    assert_eq!(fs::read_to_string(own.join("new")).unwrap(), "yes");
    println!("a confined program can do only what it should");
}

fn inside(own: &Path, home: &Path) {
    let confined = confine(own, "--folder").unwrap();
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
    // A link in its place could lead the next start to other files.
    #[cfg(unix)]
    refused("remove its folder", fs::remove_dir(own).err());
    let temporary = env::temp_dir().join("zero1-should-not-exist");
    refused("write to the temporary folder", fs::write(temporary, "").err());
    #[cfg(windows)]
    {
        // The second best would do for an unusual Windows, but not here.
        assert_eq!(confined, Confined::Fully);
        // On other disks, all users of the computer can often read everything. If the
        // project is on one, then so is this program.
        refused("read other programs", fs::read(env::current_exe().unwrap()).err());
        let shell = Path::new(&env::var_os("SystemRoot").unwrap()).join(r"System32\cmd.exe");
        let shell = Command::new(shell).arg("/c exit").status();
        refused("start programs", shell.err());
        let shared = through_the_network(&wallet);
        assert!(shared.is_err(), "it should not read other files through the network");
    }
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;
        refused("talk to other programs", UnixStream::connect(home.join("socket")).err());
        let shell = Command::new("/bin/sh").arg("-c").arg("true").status();
        refused("start programs", shell.err());
    }
}

/// Windows also offers whole disks to administrators through the network, and this
/// computer is part of that.
#[cfg(windows)]
fn through_the_network(path: &Path) -> std::io::Result<Vec<u8>> {
    let path = path.to_str().unwrap().replacen(':', "$", 1);
    let found = fs::read(format!(r"\\localhost\{path}"));
    println!("through the network: {:?}", found.as_ref().map(Vec::len));
    found
}
