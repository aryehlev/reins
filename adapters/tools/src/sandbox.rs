//! The sandbox (Linux; specification section 10.12, level `sandbox`): what `--sandbox-exec`
//! does inside the new user, network, mount and PID namespaces that `unshare(1)` created with
//! [`SANDBOX_ARGS`](crate::launch::SANDBOX_ARGS), as their mapped root, before it becomes the
//! program. Safe rustix calls only:
//!
//! 1. every mount becomes private (`MS_PRIVATE | MS_REC` on `/`), so nothing below propagates
//!    back to the host;
//! 2. a descriptor (`O_PATH`) is opened on each writable directory, before anything hides it;
//! 3. every mount of `/proc/self/mountinfo` that a path can reach is remounted read-only (a bind
//!    remount), keeping its `nosuid`, `nodev`, `noexec` and access-time flags, which the kernel
//!    locks. A mount under another one is out of reach, for the program too: systemd, for example,
//!    mounts `binfmt_misc` on top of its own automount point;
//! 4. an empty `tmpfs` replaces the temporary directory (mode 1777), the home directory
//!    (mode 0700; unless it is `/` or does not exist), the directories of the machine's runtime
//!    sockets ([`RUNTIME_DIRS`], mode 0755: the session and system buses, systemd, the users'
//!    runtime directories, container daemons, agents), keeping only the symbolic links at their
//!    top level, and the session's runtime directory named by `XDG_RUNTIME_DIR` (mode 0700), the
//!    outer one first;
//! 5. each writable directory is bound back from its descriptor (its mount point is created
//!    first if a `tmpfs` now hides it) and that bind is remounted read-write;
//! 6. a fresh `proc` is mounted on `/proc`, so the program sees its own PID namespace only;
//! 7. every capability is dropped: the bounding, ambient, effective, permitted and inheritable
//!    sets. The program runs as the mapped root, and without this it could remount the file
//!    system read-write again;
//! 8. `no_new_privs` is set, so no program it executes gains privileges (set-user-ID files,
//!    file capabilities);
//! 9. it returns to its working directory, through the new mounts; when they hide it, that is an
//!    error, unless the launch lets the program start in `/` instead
//!    ([`any_directory`](crate::launch::Sandbox::any_directory)).
//!
//! The program's environment loses the variables that name a session's sockets
//! ([`SESSION_VARIABLES`]).
//!
//! Any failure ends the stage with one line on standard error and exit code 125
//! ([`SETUP_FAILED`](crate::launch::SETUP_FAILED)), before the program ran: the executor's probe
//! performs the whole sequence once, so a machine where a step fails does not offer `sandbox`.
//!
//! Limits: a Unix socket the host binds on another path the sandbox can read stays reachable
//! (the network namespace removes network interfaces and abstract sockets, not the file
//! system's sockets); the `tmpfs` mounts are bounded only by the kernel's default (half the
//! memory) and the program's `file_size_mb` limit; programs installed under the home directory
//! are hidden with it.

use std::ffi::OsString;
use std::fs;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags};
use rustix::mount::{MountFlags, MountPropagationFlags};
use rustix::thread::{CapabilitySet, CapabilitySets};

/// The directories of the machine's runtime sockets, replaced by empty ones.
pub(crate) const RUNTIME_DIRS: [&str; 2] = ["/run", "/var/run"];

/// The variables that name a session's sockets, removed from the program's environment.
pub(crate) const SESSION_VARIABLES: [&str; 5] = [
    "DBUS_SESSION_BUS_ADDRESS",
    "DBUS_SYSTEM_BUS_ADDRESS",
    "SSH_AUTH_SOCK",
    "GPG_AGENT_INFO",
    "XDG_RUNTIME_DIR",
];

/// A directory replaced by an empty `tmpfs`.
#[derive(Debug)]
struct Private {
    dir: PathBuf,
    mode: &'static std::ffi::CStr,
    /// The symbolic links at its top level, made again in the empty one (`/run/current-system`
    /// on NixOS, `/run/shm`, ...).
    links: Vec<(OsString, PathBuf)>,
}

/// What `--sandbox-exec` sets up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Setup {
    /// The directories that stay writable.
    pub(crate) writable: Vec<PathBuf>,
    /// The home directory to hide.
    pub(crate) home: Option<PathBuf>,
    /// The temporary directory to replace.
    pub(crate) tmp: PathBuf,
    /// Whether to start in `/` when the working directory is hidden.
    pub(crate) any_directory: bool,
}

/// Perform steps 1 to 9 of the module documentation on this process.
pub(crate) fn enter(setup: &Setup) -> Result<(), String> {
    let cwd = std::env::current_dir()
        .map_err(|error| format!("cannot read the working directory: {error}"))?;
    rustix::mount::mount_change(
        "/",
        MountPropagationFlags::PRIVATE | MountPropagationFlags::REC,
    )
    .map_err(|error| format!("cannot make the mounts private: {error}"))?;

    let mut writable: Vec<(PathBuf, OwnedFd)> = Vec::new();
    for path in &setup.writable {
        let real = fs::canonicalize(path)
            .map_err(|error| format!("cannot find the writable {}: {error}", path.display()))?;
        if real.parent().is_none() {
            return Err("the root directory cannot be writable".to_owned());
        }
        let fd = rustix::fs::open(
            &real,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| format!("cannot open the writable {}: {error}", real.display()))?;
        writable.push((real, fd));
    }
    writable.sort_by_key(|(path, _)| depth(path));
    writable.dedup_by(|a, b| a.0 == b.0);

    let mounts = reachable(&parse_mountinfo(
        &fs::read("/proc/self/mountinfo")
            .map_err(|error| format!("cannot read the mounts: {error}"))?,
    )?);
    for mount in &mounts {
        rustix::mount::mount_remount(
            &mount.point,
            MountFlags::BIND | MountFlags::RDONLY | mount.locked(),
            "",
        )
        .map_err(|error| format!("cannot make {} read-only: {error}", mount.point.display()))?;
    }

    for Private { dir, mode, links } in private_dirs(setup)? {
        if !dir.exists() {
            fs::create_dir_all(&dir).map_err(|error| {
                format!("cannot create the mount point {}: {error}", dir.display())
            })?;
        }
        rustix::mount::mount(
            "tmpfs",
            &dir,
            "tmpfs",
            MountFlags::NOSUID | MountFlags::NODEV,
            Some(mode),
        )
        .map_err(|error| format!("cannot replace {} by an empty one: {error}", dir.display()))?;
        for (name, target) in links {
            std::os::unix::fs::symlink(&target, dir.join(&name)).map_err(|error| {
                format!(
                    "cannot make the link {} again: {error}",
                    dir.join(&name).display()
                )
            })?;
        }
    }

    for (path, fd) in &writable {
        if !path.exists() {
            fs::create_dir_all(path).map_err(|error| {
                format!("cannot create the mount point {}: {error}", path.display())
            })?;
        }
        let source = format!("/proc/self/fd/{}", fd.as_raw_fd());
        rustix::mount::mount_bind_recursive(source.as_str(), path)
            .map_err(|error| format!("cannot bind the writable {}: {error}", path.display()))?;
        let locked = mount_of(&mounts, path).map_or(MountFlags::empty(), Mount::locked);
        rustix::mount::mount_remount(path, MountFlags::BIND | locked, "")
            .map_err(|error| format!("cannot make {} writable: {error}", path.display()))?;
    }
    drop(writable);

    rustix::mount::mount(
        "proc",
        "/proc",
        "proc",
        MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
        None,
    )
    .map_err(|error| format!("cannot mount a fresh /proc: {error}"))?;
    drop_capabilities()?;
    rustix::thread::set_no_new_privs(true)
        .map_err(|error| format!("cannot set no_new_privs: {error}"))?;
    let entered = match std::env::set_current_dir(&cwd) {
        Err(error) if setup.any_directory && error.kind() == std::io::ErrorKind::NotFound => {
            std::env::set_current_dir("/")
        }
        entered => entered,
    };
    entered.map_err(|error| {
        format!(
            "cannot enter the working directory {} in the sandbox: {error}",
            cwd.display()
        )
    })
}

/// The directories replaced by an empty `tmpfs`, outer first, with the mount data.
fn private_dirs(setup: &Setup) -> Result<Vec<Private>, String> {
    let tmp = fs::canonicalize(&setup.tmp).map_err(|error| {
        format!(
            "cannot find the temporary directory {}: {error}",
            setup.tmp.display()
        )
    })?;
    let mut dirs = Vec::new();
    let mut push = |dir: PathBuf, mode, links| {
        dirs.push(Private { dir, mode, links });
    };
    if tmp.parent().is_some() {
        push(tmp, c"mode=1777", Vec::new());
    }
    for name in RUNTIME_DIRS {
        // A link (`/var/run` to `/run`) is the directory it names; one that is missing has
        // nothing to hide.
        if let Some(dir) = fs::canonicalize(name)
            .ok()
            .filter(|dir| dir.is_dir() && dir.parent().is_some())
        {
            let links = top_links(&dir)?;
            push(dir, c"mode=0755", links);
        }
    }
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .and_then(|dir| fs::canonicalize(dir).ok())
        .filter(|dir| dir.is_dir() && dir.parent().is_some())
    {
        push(dir, c"mode=0700", Vec::new());
    }
    if let Some(home) = &setup.home {
        match fs::canonicalize(home) {
            // Nothing to hide.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "cannot find the home directory {}: {error}",
                    home.display()
                ))
            }
            Ok(home) if home.parent().is_none() => {}
            Ok(home) if !home.is_dir() => {
                return Err(format!(
                    "the home directory {} is not a directory",
                    home.display()
                ))
            }
            Ok(home) => push(home, c"mode=0700", Vec::new()),
        }
    }
    dirs.sort_by_key(|private| depth(&private.dir));
    dirs.dedup_by(|a, b| a.dir == b.dir);
    Ok(dirs)
}

/// The symbolic links directly in `dir`, with their targets.
fn top_links(dir: &Path) -> Result<Vec<(OsString, PathBuf)>, String> {
    let entries =
        fs::read_dir(dir).map_err(|error| format!("cannot list {}: {error}", dir.display()))?;
    let mut links = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot list {}: {error}", dir.display()))?;
        if entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
            if let Ok(target) = fs::read_link(entry.path()) {
                links.push((entry.file_name(), target));
            }
        }
    }
    Ok(links)
}

fn depth(path: &Path) -> usize {
    path.components().count()
}

fn drop_capabilities() -> Result<(), String> {
    for bit in 0..64u32 {
        match rustix::thread::remove_capability_from_bounding_set(CapabilitySet::from_bits_retain(
            1 << bit,
        )) {
            // Past the kernel's last capability.
            Ok(()) | Err(rustix::io::Errno::INVAL) => {}
            Err(error) => {
                return Err(format!(
                    "cannot drop capability {bit} from the bounding set: {error}"
                ))
            }
        }
    }
    match rustix::thread::clear_ambient_capability_set() {
        Ok(()) | Err(rustix::io::Errno::INVAL) => {}
        Err(error) => return Err(format!("cannot clear the ambient capabilities: {error}")),
    }
    rustix::thread::set_capabilities(
        None,
        CapabilitySets {
            effective: CapabilitySet::empty(),
            permitted: CapabilitySet::empty(),
            inheritable: CapabilitySet::empty(),
        },
    )
    .map_err(|error| format!("cannot drop the capabilities: {error}"))
}

/// One line of `/proc/self/mountinfo`: where the mount is and its per-mount options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mount {
    /// The mount's ID.
    id: u64,
    /// The ID of the mount it is mounted on.
    parent: u64,
    /// The mount point.
    pub(crate) point: PathBuf,
    /// The per-mount options (`rw`, `nosuid`, `relatime`, ...).
    pub(crate) options: Vec<String>,
}

impl Mount {
    /// The flags a remount must keep: those the kernel locks in a user namespace (`nosuid`,
    /// `nodev`, `noexec` and the access-time flags, `strictatime` when neither `relatime` nor
    /// `noatime` is set), and `nosymfollow`.
    pub(crate) fn locked(&self) -> MountFlags {
        let mut flags = MountFlags::empty();
        for option in &self.options {
            flags |= match option.as_str() {
                "nosuid" => MountFlags::NOSUID,
                "nodev" => MountFlags::NODEV,
                "noexec" => MountFlags::NOEXEC,
                "noatime" => MountFlags::NOATIME,
                "nodiratime" => MountFlags::NODIRATIME,
                "relatime" => MountFlags::RELATIME,
                "nosymfollow" => MountFlags::NOSYMFOLLOW,
                _ => MountFlags::empty(),
            };
        }
        if !flags.intersects(MountFlags::NOATIME | MountFlags::RELATIME) {
            flags |= MountFlags::STRICTATIME;
        }
        flags
    }
}

/// The mounts that a path reaches, in their order: not those with another mount on top of them, nor
/// those below a directory that another mount covers. Remounting such a mount by its path would
/// change the one that covers it, with the wrong flags.
pub(crate) fn reachable(mounts: &[Mount]) -> Vec<Mount> {
    // Something is mounted on the mount's own root.
    let under = |mount: &Mount| {
        mounts.iter().any(|other| {
            other.id != mount.id && other.parent == mount.id && other.point == mount.point
        })
    };
    // Something was mounted later, on the same parent, over a directory that leads to the mount.
    let hidden = |mount: &Mount| {
        mounts.iter().any(|other| {
            other.parent == mount.parent
                && other.point != mount.point
                && mount.point.starts_with(&other.point)
        })
    };
    let parent = |mount: &Mount| {
        mounts
            .iter()
            .find(|other| other.id == mount.parent && other.id != mount.id)
    };
    mounts
        .iter()
        .filter(|mount| {
            !under(mount)
                && !std::iter::successors(Some(*mount), |mount| parent(mount))
                    // Longer than any chain of parents, should the list be inconsistent.
                    .take(mounts.len())
                    .any(hidden)
        })
        .cloned()
        .collect()
}

/// Parse `/proc/self/mountinfo` (`proc(5)`): the first two fields are the IDs of the mount and of its
/// parent, the fifth is the mount point, with spaces, tabs, newlines and backslashes escaped in octal,
/// the sixth the per-mount options.
pub(crate) fn parse_mountinfo(text: &[u8]) -> Result<Vec<Mount>, String> {
    let mut mounts = Vec::new();
    for line in text.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&[u8]> = line.split(|byte| *byte == b' ').collect();
        let id = |at: usize| std::str::from_utf8(fields.get(at)?).ok()?.parse().ok();
        let (Some(id), Some(parent), Some(point), Some(options)) =
            (id(0), id(1), fields.get(4), fields.get(5))
        else {
            return Err(format!(
                "cannot read the mount line {:?}",
                String::from_utf8_lossy(line)
            ));
        };
        let point = PathBuf::from(OsString::from_vec(unescape(point)));
        if !point.is_absolute() {
            return Err(format!(
                "the mount point {} is not absolute",
                point.display()
            ));
        }
        mounts.push(Mount {
            id,
            parent,
            point,
            options: String::from_utf8_lossy(options)
                .split(',')
                .map(str::to_owned)
                .collect(),
        });
    }
    Ok(mounts)
}

fn unescape(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut at = 0;
    while at < field.len() {
        let octal = field.get(at + 1..at + 4).filter(|digits| {
            field[at] == b'\\' && digits.iter().all(|digit| (b'0'..=b'7').contains(digit))
        });
        match octal {
            Some(digits) => {
                let value = digits
                    .iter()
                    .fold(0u32, |value, digit| value * 8 + u32::from(digit - b'0'));
                out.push(u8::try_from(value).unwrap_or(b'?'));
                at += 4;
            }
            None => {
                out.push(field[at]);
                at += 1;
            }
        }
    }
    out
}

/// The mount `path` is on: the one with the longest mount point that contains it (whole
/// components), the last listed among equals (it is on top).
pub(crate) fn mount_of<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
    let mut best: Option<&Mount> = None;
    for mount in mounts {
        if path.starts_with(&mount.point)
            && best.is_none_or(|best| depth(&mount.point) >= depth(&best.point))
        {
            best = Some(mount);
        }
    }
    best
}

/// Whether `path` is normal: absolute, no `.` or `..`.
#[cfg(test)]
fn normal(path: &Path) -> bool {
    path.is_absolute()
        && path.components().all(|part| {
            matches!(
                part,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNTINFO: &str = "\
22 1 0:21 / / rw,relatime shared:1 - ext4 /dev/root rw
23 22 0:22 / /proc rw,nosuid,nodev,noexec,relatime shared:2 - proc proc rw
24 22 0:23 / /tmp rw,nosuid,nodev - tmpfs tmpfs rw
25 22 0:24 / /home/a\\040b rw,noatime,nodiratime - ext4 /dev/x rw
26 25 0:25 / /home/a\\040b/c\\134d rw,nosymfollow - ext4 /dev/y rw
27 22 0:26 / /tmp ro,nosuid,nodev,noexec,relatime - tmpfs tmpfs rw
";

    #[test]
    fn mountinfo_is_parsed_with_escapes() {
        let mounts = parse_mountinfo(MOUNTINFO.as_bytes()).unwrap();
        let points: Vec<&Path> = mounts.iter().map(|mount| mount.point.as_path()).collect();
        assert_eq!(
            points,
            [
                Path::new("/"),
                Path::new("/proc"),
                Path::new("/tmp"),
                Path::new("/home/a b"),
                Path::new("/home/a b/c\\d"),
                Path::new("/tmp"),
            ]
        );
        assert!(points.iter().all(|point| normal(point)));
        assert_eq!(
            mounts[1].options,
            ["rw", "nosuid", "nodev", "noexec", "relatime"]
        );
        assert!(parse_mountinfo(b"1 2 3\n").is_err());
        assert!(parse_mountinfo(b"x 2 0:1 / / rw - x y rw\n").is_err());
        assert!(parse_mountinfo(b"1 2 0:1 / relative rw - x y rw\n").is_err());
        assert_eq!(unescape(b"a\\012b\\"), b"a\nb\\");
        assert_eq!(unescape(b"\\08x"), b"\\08x");
    }

    /// The flags a remount must carry, or the kernel refuses it in a user namespace (EPERM).
    /// Revert check: without the strictatime rule the root mount of a strictatime system would
    /// be remounted relatime and refused.
    #[test]
    fn locked_flags_are_carried() {
        let mounts = parse_mountinfo(MOUNTINFO.as_bytes()).unwrap();
        assert_eq!(mounts[0].locked(), MountFlags::RELATIME);
        assert_eq!(
            mounts[1].locked(),
            MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC | MountFlags::RELATIME
        );
        assert_eq!(
            mounts[2].locked(),
            MountFlags::NOSUID | MountFlags::NODEV | MountFlags::STRICTATIME
        );
        assert_eq!(
            mounts[3].locked(),
            MountFlags::NOATIME | MountFlags::NODIRATIME
        );
        assert_eq!(
            mounts[4].locked(),
            MountFlags::NOSYMFOLLOW | MountFlags::STRICTATIME
        );
    }

    /// Only what a path reaches is remounted. Revert check: on a systemd machine the sandbox remounted
    /// `binfmt_misc` with the flags of the automount point under it, which the kernel refuses.
    #[test]
    fn a_mount_under_another_one_is_out_of_reach() {
        let mounts = parse_mountinfo(
            b"\
22 1 0:21 / / rw,relatime shared:1 - ext4 /dev/root rw
23 22 0:22 / /proc rw,nosuid,nodev,noexec,relatime shared:2 - proc proc rw
24 23 0:23 / /proc/sys/fs/binfmt_misc rw,relatime shared:3 - autofs systemd-1 rw
25 24 0:24 / /proc/sys/fs/binfmt_misc rw,nosuid,nodev,noexec,relatime shared:4 - binfmt_misc binfmt_misc rw
26 22 0:25 / /a/b rw,relatime - tmpfs hidden rw
27 26 0:26 / /a/b/c rw,relatime - tmpfs hidden rw
28 22 0:27 / /a rw,noatime - tmpfs over rw
29 28 0:28 / /a/b rw,nodev,relatime - tmpfs seen rw
30 22 0:29 / /s rw,relatime - tmpfs under rw
31 30 0:30 / /s/x rw,relatime - tmpfs hidden rw
32 30 0:31 / /s rw,nosuid,relatime - tmpfs top rw
33 22 0:32 / /ab rw,relatime - tmpfs beside rw
",
        )
        .unwrap();
        let ids: Vec<u64> = reachable(&mounts).iter().map(|mount| mount.id).collect();
        assert_eq!(ids, [22, 23, 25, 28, 29, 32, 33]);
    }

    #[test]
    fn a_path_is_on_the_deepest_mount_that_contains_it() {
        let mounts = parse_mountinfo(MOUNTINFO.as_bytes()).unwrap();
        let point =
            |path: &str| mount_of(&mounts, Path::new(path)).map(|mount| mount.point.clone());
        assert_eq!(point("/etc/x"), Some(PathBuf::from("/")));
        assert_eq!(point("/home/a b/x"), Some(PathBuf::from("/home/a b")));
        assert_eq!(
            point("/home/a b/c\\d/e"),
            Some(PathBuf::from("/home/a b/c\\d"))
        );
        // Whole components only.
        assert_eq!(point("/tmpfoo"), Some(PathBuf::from("/")));
        // The last of two mounts on one point is on top.
        assert_eq!(
            mount_of(&mounts, Path::new("/tmp/w")).unwrap().options[0],
            "ro"
        );
    }

    #[test]
    fn private_dirs_go_outer_first_and_skip_a_missing_home() {
        let dir = std::env::temp_dir();
        let real = fs::canonicalize(&dir).unwrap();
        let inner = real.join(format!("reins-sandbox-unit-{}", std::process::id()));
        fs::create_dir_all(&inner).unwrap();
        let dirs = private_dirs(&Setup {
            writable: Vec::new(),
            home: Some(inner.clone()),
            tmp: dir.clone(),
            any_directory: false,
        })
        .unwrap();
        // The temporary and home directories, then (when they exist) the runtime directories.
        let order: Vec<&Path> = dirs
            .iter()
            .map(|private| private.dir.as_path())
            .filter(|dir| dir.starts_with(&real))
            .collect();
        assert_eq!(order, [real.as_path(), inner.as_path()]);
        let depths: Vec<usize> = dirs.iter().map(|private| depth(&private.dir)).collect();
        assert!(depths.windows(2).all(|pair| pair[0] <= pair[1]), "{dirs:?}");
        if let Ok(run) = fs::canonicalize("/run") {
            let hidden = dirs
                .iter()
                .find(|private| private.dir == run)
                .unwrap_or_else(|| panic!("{dirs:?}"));
            assert_eq!(hidden.links, top_links(&run).unwrap());
            assert_eq!(dirs.iter().filter(|private| private.dir == run).count(), 1);
        }
        let file = inner.join("file");
        fs::write(&file, b"x").unwrap();
        let error = private_dirs(&Setup {
            writable: Vec::new(),
            home: Some(file),
            tmp: dir.clone(),
            any_directory: false,
        })
        .unwrap_err();
        assert!(error.contains("not a directory"), "{error}");
        let missing = private_dirs(&Setup {
            writable: Vec::new(),
            home: Some(inner.join("missing")),
            tmp: dir.clone(),
            any_directory: false,
        })
        .unwrap();
        let under = |dirs: &[Private]| dirs.iter().filter(|p| p.dir.starts_with(&real)).count();
        assert_eq!(under(&missing), 1);
        let root_home = private_dirs(&Setup {
            writable: Vec::new(),
            home: Some(PathBuf::from("/")),
            tmp: dir,
            any_directory: false,
        })
        .unwrap();
        assert_eq!(under(&root_home), 1);
        assert!(root_home
            .iter()
            .all(|private| private.dir != Path::new("/")));
        fs::remove_dir_all(&inner).unwrap();
    }
}
