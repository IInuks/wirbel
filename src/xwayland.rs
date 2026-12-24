//! Finding Xwayland. wirbel runs in one Bedrock stratum and its clients come from another, so the
//! binary may be anywhere: on the `PATH`, in the cross directory, or only in another stratum. Each
//! candidate has to prove that it runs here: a binary of another stratum may be visible, but lack
//! its libraries.
//!
//! An idle Xwayland takes about 100 MB, and every invisible window has one of its own. So what
//! starts first is a waiter ([`wait_for_client`], the wirbel binary under another option): it holds
//! the sockets of the display and becomes the server when the first X11 program connects.

use std::{
    env, fs, io,
    os::{
        fd::RawFd,
        unix::{fs::PermissionsExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// The option that makes the wirbel binary a waiter. Not in the usage, only the shim uses it.
pub const WAIT_OPTION: &str = "--wait-for-x11";
/// Between the command of the server and the arguments Smithay gives it.
const SEPARATOR: &str = "--";

const NAME: &str = "Xwayland";
/// Inside a stratum. Plain `Xwayland` would find the shim again.
const IN_STRATUM: &str = "/usr/bin/Xwayland";
const CROSS: &str = "/bedrock/cross/bin/Xwayland";
const STRATA: &str = "/bedrock/strata";
const STRAT: &str = "/bedrock/bin/strat";

/// A way to run Xwayland: the program, and what goes before its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binary(pub Vec<String>);

impl Binary {
    fn of(words: &[&str]) -> Self {
        Self(words.iter().map(ToString::to_string).collect())
    }

    /// Whether this is what running `Xwayland` from the `PATH` gets anyway.
    fn is_plain(&self) -> bool {
        self.0.len() == 1 && self.0[0] == NAME
    }

    fn runs(&self) -> bool {
        let Some((program, args)) = self.0.split_first() else {
            return false;
        };
        Command::new(program)
            .args(args)
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// This server, started by `waiter` (a wirbel binary) once an X11 program connects. `None` if
    /// the server has no full path: the plain name would find the shim again.
    pub fn behind(&self, waiter: &Path) -> Option<Self> {
        let mut server = self.0.clone();
        if self.is_plain() {
            server[0] = find_in_path(NAME)?;
        }
        let mut words = vec![waiter.to_str()?.to_string(), WAIT_OPTION.to_string()];
        words.append(&mut server);
        words.push(SEPARATOR.to_string());
        Some(Self(words))
    }

    /// Smithay only ever runs `Xwayland` from the `PATH`. A script of that name in a directory of
    /// its own makes that this binary. The shell reads the script after the spawn, so nobody else
    /// can tell when it is no longer needed: it removes itself.
    pub fn shim(&self, directory: &Path) -> io::Result<Option<OsPath>> {
        if self.is_plain() {
            return Ok(None);
        }
        fs::create_dir_all(directory)?;
        let script = directory.join(NAME);
        let quoted: Vec<String> = self.0.iter().map(|word| shell_quote(word)).collect();
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nrm -f {}; rmdir {} 2>/dev/null\nexec {} \"$@\"\n",
                shell_quote(&script.to_string_lossy()),
                shell_quote(&directory.to_string_lossy()),
                quoted.join(" ")
            ),
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;

        let mut paths = vec![directory.to_path_buf()];
        paths.extend(env::var_os("PATH").iter().flat_map(env::split_paths));
        let path = env::join_paths(paths).map_err(io::Error::other)?;
        Ok(Some(OsPath(path)))
    }
}

/// A value for `PATH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsPath(pub std::ffi::OsString);

fn shell_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

fn find_in_path(name: &str) -> Option<String> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|directory| directory.join(name))
        .find(|path| path.is_absolute() && path.is_file())?
        .into_os_string()
        .into_string()
        .ok()
}

/// The descriptors after each `option` in the arguments of an X server.
fn descriptors(args: &[String], option: &str) -> Vec<RawFd> {
    args.windows(2)
        .filter(|pair| pair[0] == option)
        .filter_map(|pair| pair[1].parse().ok())
        .collect()
}

/// Waits until a program connects to one of `sockets`. False if the other end of `compositor`
/// closed before that.
fn client_came(sockets: &[RawFd], compositor: &[RawFd]) -> io::Result<bool> {
    let entry = |fd: &RawFd, events| libc::pollfd {
        fd: *fd,
        events,
        revents: 0,
    };
    let mut polls: Vec<libc::pollfd> = sockets
        .iter()
        .map(|fd| entry(fd, libc::POLLIN))
        // A closed peer is reported without asking for it.
        .chain(compositor.iter().map(|fd| entry(fd, 0)))
        .collect();
    loop {
        // SAFETY: valid entries, as many as given.
        let ready = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, -1) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        let (sockets, compositor) = polls.split_at(sockets.len());
        if compositor.iter().any(|poll| poll.revents != 0) {
            return Ok(false);
        }
        if sockets.iter().any(|poll| poll.revents != 0) {
            return Ok(true);
        }
    }
}

/// What the waiter does: `args` are the command of the server, `--`, and the arguments Smithay
/// passes. Becomes the server when a program connects to its display, which then finds the
/// connection waiting in the socket. Returns the exit status if it does not come to that.
pub fn wait_for_client(args: &[String]) -> i32 {
    let mut parts = args.splitn(2, |word| word == SEPARATOR);
    let (Some([program, first @ ..]), Some(rest)) = (parts.next(), parts.next()) else {
        eprintln!("wirbel: {WAIT_OPTION} is for the compositor only");
        return 2;
    };
    match client_came(&descriptors(rest, "-listenfd"), &descriptors(rest, "-wm")) {
        Ok(true) => {}
        Ok(false) => return 0,
        Err(err) => {
            eprintln!("wirbel: cannot wait for X11 programs: {err}");
            return 1;
        }
    }
    let err = Command::new(program).args(first).args(rest).exec();
    eprintln!("wirbel: cannot start {program}: {err}");
    1
}

/// Where to look, in order. `Xwayland` of the own stratum comes first, it shares the graphics
/// libraries of the compositor. The Arch stratum goes before other strata because the clients
/// come from there.
fn candidates(strata: &[String]) -> Vec<Binary> {
    let mut list = vec![Binary::of(&[NAME]), Binary::of(&[CROSS])];
    let mut strata: Vec<&str> = strata.iter().map(String::as_str).collect();
    strata.sort_by_key(|stratum| *stratum != "arch");
    list.extend(
        strata
            .into_iter()
            .map(|s| Binary::of(&[STRAT, s, IN_STRATUM])),
    );
    list
}

fn strata_with_xwayland() -> Vec<String> {
    let Ok(entries) = fs::read_dir(STRATA) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| {
            let path: PathBuf = entry.path().join("usr/bin").join(NAME);
            path.exists()
        })
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

/// The Xwayland to run: `configured`, or the first candidate that works. A configured path that
/// does not work is an error of the user and gets no replacement, but a word in the log.
pub fn locate(configured: Option<&str>) -> Option<Binary> {
    if let Some(path) = configured {
        let binary = Binary::of(&[path]);
        if binary.runs() {
            return Some(binary);
        }
        tracing::error!(path, "the configured xwayland does not run");
        return None;
    }
    let strata = strata_with_xwayland();
    candidates(&strata).into_iter().find(Binary::runs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_own_stratum_goes_first_then_arch() {
        let strata = ["debian".to_string(), "arch".to_string()];
        let list = candidates(&strata);
        assert!(list[0].is_plain());
        assert_eq!(list[1], Binary::of(&[CROSS]));
        assert_eq!(list[2], Binary::of(&[STRAT, "arch", IN_STRATUM]));
        assert_eq!(list[3], Binary::of(&[STRAT, "debian", IN_STRATUM]));
    }

    /// The shim stays on the `PATH`, so a plain name would land in it again, forever.
    #[test]
    fn every_candidate_but_the_first_names_its_binary_in_full() {
        let list = candidates(&["arch".to_string()]);
        for binary in &list[1..] {
            assert!(binary.0.last().unwrap().starts_with('/'), "{binary:?}");
        }
    }

    #[test]
    fn a_plain_binary_needs_no_shim() {
        let directory = env::temp_dir().join("wirbel-no-shim");
        assert_eq!(Binary::of(&[NAME]).shim(&directory).unwrap(), None);
        assert!(!directory.exists());
    }

    #[test]
    fn a_program_that_fails_does_not_count() {
        assert!(!Binary::of(&["false"]).runs());
        assert!(!Binary::of(&["/nonexistent/Xwayland"]).runs());
        assert_eq!(locate(Some("/nonexistent/Xwayland")), None);
    }

    #[test]
    fn the_shim_passes_on_arguments_and_survives_odd_paths() {
        let directory = env::temp_dir().join(format!("wirbel-shim-{}", std::process::id()));
        let binary = Binary::of(&["/bin/echo", "it's"]);
        let path = binary.shim(&directory).unwrap().unwrap();
        let output = Command::new(NAME)
            .env("PATH", path.0)
            .args(["a b", "c"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "it's a b c\n");
        assert!(!directory.exists(), "the shim removes itself");
    }

    #[test]
    fn a_waiter_goes_in_front_of_the_server() {
        let waiter = Path::new("/usr/bin/wirbel");
        let binary = Binary::of(&[STRAT, "arch", IN_STRATUM]);
        assert_eq!(
            binary.behind(waiter),
            Some(Binary::of(&[
                "/usr/bin/wirbel",
                WAIT_OPTION,
                STRAT,
                "arch",
                IN_STRATUM,
                SEPARATOR,
            ]))
        );
    }

    #[test]
    fn descriptors_follow_their_option() {
        let args = ":2 -wm 37 -displayfd 47 -listenfd 44 -listenfd 45";
        let args: Vec<String> = args.split(' ').map(str::to_string).collect();
        assert_eq!(descriptors(&args, "-listenfd"), [44, 45]);
        assert_eq!(descriptors(&args, "-wm"), [37]);
    }

    #[test]
    fn the_waiter_sees_a_client_and_the_end_of_the_compositor() {
        use std::os::{
            fd::AsRawFd,
            unix::net::{UnixListener, UnixStream},
        };
        let path = env::temp_dir().join(format!("wirbel-wait-{}", std::process::id()));
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let (compositor, server) = UnixStream::pair().unwrap();
        let fds = ([listener.as_raw_fd()], [server.as_raw_fd()]);
        let client = UnixStream::connect(&path).unwrap();
        assert!(client_came(&fds.0, &fds.1).unwrap());
        // The connection is still there for the server.
        listener.accept().unwrap();
        drop(client);
        drop(compositor);
        assert!(!client_came(&fds.0, &fds.1).unwrap());
        fs::remove_file(&path).unwrap();
    }
}
