//! Limits what a node or a miner can do on its computer.
//!
//! A node talks to strangers. If one of them ever finds a hole in it, they should
//! not get at the wallet, or at anything else that its owner has. So the program
//! gives up what it doesn't need before it talks to anyone: it can write only in
//! its own folder, cannot read the files of its owner, and cannot start programs.
//! There is no way back. A miner does the same, because all that it hears comes from
//! the node.
//!
//! - Linux does this through [Landlock], which programs can use without any special
//!   rights. Older versions of Linux know only parts of it, or none. A filter for
//!   system calls also keeps the node from other programs, such as the one that
//!   draws the screen or the terminal, which could do for it what it cannot do itself.
//! - macOS does it only for programs that are started inside, so this one starts
//!   itself again through `sandbox-exec`.
//! - Windows also does it only for programs that are started inside. So this one
//!   starts itself again, waits for that program, and passes on what it prints. See
//!   the crate `zero1-confine`.
//!
//! [Landlock]: https://docs.kernel.org/userspace-api/landlock.html

use std::path::{self, Path};

/// How well it worked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confined {
    Fully,
    /// This system knows only a part of the limits.
    Partly,
    /// This system knows none of them.
    No,
}

/// Gives up everything but `folder`, which has to exist, and the network. This has
/// to come before other threads start, because those would keep what they can do. On
/// macOS and Windows, it returns only in the program that starts inside. `option` is the
/// one that tells this program its folder.
pub fn confine(folder: &Path, option: &str) -> Result<Confined, String> {
    // Windows has a second form for paths, which not every part of it understands.
    let folder = if cfg!(windows) { path::absolute(folder) } else { folder.canonicalize() };
    system::confine(&folder.map_err(|error| error.to_string())?, option)
}

#[cfg(target_os = "linux")]
mod system {
    use std::{collections::BTreeMap, env::consts::ARCH, fs, process};

    use landlock::{
        ABI, Access, AccessFs, BitFlags, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetError,
        RulesetStatus, Scope, path_beneath_rules,
    };
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
        SeccompRule, TargetArch, apply_filter,
    };

    use super::*;

    /// The newest version that this knows. On older systems, what is missing there
    /// is left out.
    const VERSION: ABI = ABI::V6;

    /// What programs need to look up names on the internet, and to learn about the
    /// processor. Nothing private is there. The rest of `/proc` would show which other
    /// programs run, and with which options.
    const READABLE: [&str; 12] = [
        "/dev/null",
        "/dev/urandom",
        "/etc",
        "/lib",
        "/lib64",
        "/proc/cpuinfo",
        "/proc/meminfo",
        "/proc/self",
        "/proc/sys",
        "/run/systemd/resolve",
        "/sys/devices/system",
        "/usr",
    ];

    /// What a node never does, but a stranger could use to get around the rest.
    const FORBIDDEN: &[i64] = &[
        libc::SYS_add_key,
        libc::SYS_bpf,
        libc::SYS_execve,
        libc::SYS_execveat,
        // A copy of itself could stay after the owner has stopped it.
        #[cfg(target_arch = "x86_64")]
        libc::SYS_fork,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_vfork,
        // This could do everything else, past this filter.
        libc::SYS_io_uring_setup,
        libc::SYS_keyctl,
        libc::SYS_kill,
        libc::SYS_mount,
        libc::SYS_mq_open,
        // Memory and messages that other programs of the same user share, for example
        // with what draws the screen.
        libc::SYS_msgctl,
        libc::SYS_msgget,
        libc::SYS_msgrcv,
        libc::SYS_msgsnd,
        libc::SYS_perf_event_open,
        libc::SYS_pidfd_open,
        libc::SYS_pidfd_send_signal,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_ptrace,
        libc::SYS_request_key,
        libc::SYS_rt_sigqueueinfo,
        libc::SYS_rt_tgsigqueueinfo,
        libc::SYS_semctl,
        libc::SYS_semget,
        libc::SYS_semop,
        libc::SYS_semtimedop,
        libc::SYS_setns,
        libc::SYS_shmat,
        libc::SYS_shmctl,
        libc::SYS_shmget,
        libc::SYS_tkill,
        libc::SYS_unshare,
        libc::SYS_userfaultfd,
    ];

    /// Some systems have a second number for each call, which has this added.
    const X32: i64 = 0x4000_0000;

    /// These type into the terminal that the program was started from. Whatever they
    /// type would run there once the program ends, without any limits.
    const TYPING: [u32; 2] = [libc::TIOCSTI as u32, libc::TIOCLINUX as u32];

    /// The internet, and what the system says about its connections. What is missing
    /// here leads to other programs on this computer.
    const NETWORKS: [i32; 3] = [libc::AF_INET, libc::AF_INET6, libc::AF_NETLINK];

    pub fn confine(folder: &Path, _option: &str) -> Result<Confined, String> {
        let files = limit_files(folder).map_err(|error| error.to_string())?;
        let is_filtered = match TargetArch::try_from(ARCH) {
            Ok(arch) => {
                for filter in [filter(arch), no_new_clone(arch)] {
                    let filter = filter.map_err(|error| error.to_string())?;
                    apply_filter(&filter).map_err(|error| error.to_string())?;
                }
                true
            }
            Err(_) => false,
        };
        Ok(match (files, is_filtered) {
            (RulesetStatus::FullyEnforced, true) => Confined::Fully,
            (RulesetStatus::NotEnforced, false) => Confined::No,
            _ => Confined::Partly,
        })
    }

    fn filter(arch: TargetArch) -> Result<BpfProgram, seccompiler::BackendError> {
        let other_network = NETWORKS.map(|network| {
            let network = network as u64;
            SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, network)
        });
        let other_network = other_network.into_iter().collect::<Result<_, _>>()?;
        // Without a rule, a call is always refused.
        let mut calls: BTreeMap<_, _> = FORBIDDEN.iter().map(|call| (*call, Vec::new())).collect();
        calls.insert(libc::SYS_socket, vec![SeccompRule::new(other_network)?]);
        let typing = TYPING.map(|request| {
            let (size, equal) = (SeccompCmpArgLen::Dword, SeccompCmpOp::Eq);
            SeccompRule::new(vec![SeccompCondition::new(1, size, equal, request.into())?])
        });
        calls.insert(libc::SYS_ioctl, typing.into_iter().collect::<Result<_, _>>()?);
        let one_rule = |place, size, operator, value| {
            let condition = SeccompCondition::new(place, size, operator, value)?;
            Ok::<_, seccompiler::BackendError>(vec![SeccompRule::new(vec![condition])?])
        };
        // Threads are fine, but not copies of the program.
        let thread = libc::CLONE_THREAD as u64;
        let no_thread = SeccompCmpOp::MaskedEq(thread);
        calls.insert(libc::SYS_clone, one_rule(0, SeccompCmpArgLen::Qword, no_thread, 0)?);
        // The system ends a program that has failed with a signal from itself.
        let own = u64::from(process::id());
        let to_others = one_rule(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, own)?;
        calls.insert(libc::SYS_tgkill, to_others);
        if arch == TargetArch::x86_64 {
            // For these it is a different one: ioctl, execve, ptrace, rt_sigqueueinfo,
            // rt_tgsigqueueinfo, process_vm_readv, process_vm_writev and execveat.
            const OTHERS: [i64; 8] = [514, 520, 521, 524, 536, 539, 540, 545];
            let again: Vec<_> =
                calls.iter().map(|(call, rules)| (call | X32, rules.clone())).collect();
            calls.extend(again);
            calls.extend(OTHERS.map(|call| (call | X32, Vec::new())));
        }
        let refuse = SeccompAction::Errno(libc::EACCES as u32);
        SeccompFilter::new(calls, SeccompAction::Allow, refuse, arch)?.try_into()
    }

    /// A filter can't see whether the newer form of `clone` starts a thread. If it does
    /// not seem to exist, programs use the older one.
    fn no_new_clone(arch: TargetArch) -> Result<BpfProgram, seccompiler::BackendError> {
        let numbers = [libc::SYS_clone3, libc::SYS_clone3 | X32];
        let calls = numbers.map(|call| (call, Vec::new())).into();
        let refuse = SeccompAction::Errno(libc::ENOSYS as u32);
        SeccompFilter::new(calls, SeccompAction::Allow, refuse, arch)?.try_into()
    }

    fn limit_files(folder: &Path) -> Result<RulesetStatus, RulesetError> {
        let everything = AccessFs::from_all(VERSION);
        let reading: BitFlags<AccessFs> = AccessFs::ReadFile | AccessFs::ReadDir;
        let status = Ruleset::default()
            .handle_access(everything)?
            .scope(Scope::from_all(VERSION))?
            .create()?
            // Those that don't exist are left out.
            .add_rules(path_beneath_rules(READABLE, reading))?
            // Some systems keep this in a place of their own.
            .add_rules(path_beneath_rules(fs::canonicalize("/etc/resolv.conf"), reading))?
            .add_rules(path_beneath_rules([folder], everything & !AccessFs::Execute))?
            .restrict_self()?;
        Ok(status.ruleset)
    }
}

#[cfg(target_os = "macos")]
mod system {
    use std::{env, os::unix::process::CommandExt, process::Command};

    use super::*;

    /// Set once this program runs inside.
    const INSIDE: &str = "ZERO1_CONFINED";

    /// The last rule that fits counts. All files of people are in `/Users`,
    /// other disks in `/Volumes`, and what programs keep for a while in the last two.
    /// Other programs, which could start more programs,
    /// are out of reach, except for those that look up names on the internet. The folder
    /// itself has to stay, because the next start would follow a link in its place.
    /// Without the rule about devices, it could type into the terminal that it was
    /// started from, and that would run there without any limits. The rule after it is
    /// about memory that other programs share.
    const RULES: &str = r#"(version 1)
(allow default)
(deny file-write*)
(allow file-write* (literal "/dev/null") (subpath (param "FOLDER")))
(deny file-write-unlink file-write-create (literal (param "FOLDER")))
(deny file-read-data (subpath "/Users") (subpath "/Volumes") (subpath (param "HOME"))
    (subpath "/private/tmp") (subpath "/private/var/folders"))
(allow file-read-data (literal (param "PROGRAM")) (subpath (param "FOLDER")))
(deny process-exec*)
(allow process-exec* (literal (param "PROGRAM")))
(deny process-fork)
(deny file-ioctl)
(deny ipc-sysv*)
(deny appleevent-send)
(deny network-outbound (remote unix-socket))
(allow network-outbound (literal "/private/var/run/mDNSResponder"))
(deny mach-lookup)
(allow mach-lookup
    (global-name "com.apple.SystemConfiguration.DNSConfiguration")
    (global-name "com.apple.SystemConfiguration.configd")
    (global-name "com.apple.system.logger")
    (global-name "com.apple.system.notification_center")
    (global-name "com.apple.system.opendirectoryd.libinfo"))
(deny signal)
(allow signal (target self))
"#;

    pub fn confine(folder: &Path, _option: &str) -> Result<Confined, String> {
        if env::var_os(INSIDE).is_some() {
            return Ok(Confined::Fully);
        }
        let text = |path: &Path| {
            path.to_str().map(String::from).ok_or(format!("{} is not readable", path.display()))
        };
        let program = env::current_exe().and_then(|program| program.canonicalize());
        let program = text(&program.map_err(|error| error.to_string())?)?;
        let home = env::home_dir().and_then(|home| home.canonicalize().ok());
        let home = home.map_or(Ok("/Users".into()), |home| text(&home))?;
        let mut command = Command::new("/usr/bin/sandbox-exec");
        for (name, value) in [("FOLDER", &text(folder)?), ("PROGRAM", &program), ("HOME", &home)] {
            command.arg("-D").arg(format!("{name}={value}"));
        }
        command.args(["-p", RULES, &program]).args(env::args_os().skip(1)).env(INSIDE, "yes");
        // It returns only if this failed. Otherwise the new program takes over.
        Err(command.exec().to_string())
    }
}

#[cfg(windows)]
mod system {
    use std::{env, process};

    use zero1_confine::Limits;

    use super::*;

    pub fn confine(folder: &Path, option: &str) -> Result<Confined, String> {
        match zero1_confine::limits(folder).map_err(|error| error.to_string())? {
            Limits::All => return Ok(Confined::Fully),
            Limits::Most => return Ok(Confined::Partly),
            Limits::None => {}
        }
        // It starts in the folder, because it couldn't use the current one. So a path
        // that depends on that would mislead it. The last one counts.
        let mut arguments: Vec<_> = env::args_os().skip(1).collect();
        arguments.extend([option.into(), folder.into()]);
        let code = zero1_confine::run(folder, &arguments);
        process::exit(code.map_err(|error| error.to_string())?)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod system {
    use super::*;

    pub fn confine(_folder: &Path, _option: &str) -> Result<Confined, String> {
        Ok(Confined::No)
    }
}
