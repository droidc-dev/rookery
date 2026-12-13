//! The `sd_notify` protocol, manager side (`sd_notify(3)`): the socket a service finds in
//! `$NOTIFY_SOCKET`, and the messages it sends there.
//!
//! A message is one datagram of newline-separated `KEY=VALUE` assignments. The manager learns who
//! sent it from the kernel (`SO_PASSCRED`), never from the message, so [`NotifySocket::recv`]
//! returns the sender's pid with the parsed [`Notification`]. Whether that sender may notify for a
//! unit (`NotifyAccess=`) is the supervisor's decision.
//!
//! File descriptors sent along (`FDSTORE=1`, `BARRIER=1`) are returned to the caller, which keeps
//! them (the runner's [`crate::fdstore::FdStore`]) or drops them; dropping closes them, which is
//! all a barrier needs.

use std::io::{self, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::net::{
    recvmsg, sockopt, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
};

use crate::time;

/// The largest datagram accepted; longer ones are dropped, as they can't be a valid message.
pub const MAX_MESSAGE: usize = 4096;
/// The most file descriptors one message is sure to bring (alignment may leave room for a few
/// more). A message whose descriptors don't fit is dropped, and they are closed.
pub const MAX_FDS: usize = 16;

/// What a stored descriptor is called when `FDNAME=` gave no valid name (`sd_listen_fds(3)`).
pub const DEFAULT_FD_NAME: &str = "stored";

/// Whether `name` can be a descriptor's name in `$LISTEN_FDNAMES`: at most 255 printable ASCII
/// characters, and no `:`, which separates the names.
#[must_use]
pub fn fd_name_is_valid(name: &str) -> bool {
    name.len() <= 255 && name.bytes().all(|b| (b' '..127).contains(&b) && b != b':')
}

/// `WATCHDOG=`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Watchdog {
    /// `WATCHDOG=1`: a keep-alive ping.
    Ping,
    /// `WATCHDOG=trigger`: act as if the watchdog timed out.
    Trigger,
}

/// One message, parsed. Fields the message didn't set are `None`/`false`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // One per flag the protocol has.
pub struct Notification {
    /// `READY=1`.
    pub ready: bool,
    /// `RELOADING=1`.
    pub reloading: bool,
    /// `STOPPING=1`.
    pub stopping: bool,
    /// `STATUS=`: free-form text for `systemctl status`.
    pub status: Option<String>,
    /// `MAINPID=`.
    pub main_pid: Option<u32>,
    /// `ERRNO=`.
    pub errno: Option<i32>,
    /// `BUSERROR=`.
    pub bus_error: Option<String>,
    /// `EXIT_STATUS=`.
    pub exit_status: Option<i32>,
    /// `MONOTONIC_USEC=`, sent with `RELOADING=1`.
    pub monotonic_usec: Option<u64>,
    /// `EXTEND_TIMEOUT_USEC=`.
    pub extend_timeout: Option<Duration>,
    pub watchdog: Option<Watchdog>,
    /// `WATCHDOG_USEC=`: a new watchdog timeout.
    pub watchdog_usec: Option<Duration>,
    /// `FDSTORE=1`: keep the descriptors sent with this message.
    pub fdstore: bool,
    /// `FDSTOREREMOVE=1`: drop stored descriptors named `fdname`.
    pub fdstore_remove: bool,
    /// `FDNAME=`.
    pub fdname: Option<String>,
    /// `FDPOLL=0`: don't drop the stored descriptors when the peer hangs up.
    pub fdpoll_off: bool,
    /// `BARRIER=1`: the sender waits until the descriptor it sent is closed.
    pub barrier: bool,
    /// Assignments this parser doesn't know or whose value didn't parse, as sent, so the caller
    /// can log them.
    pub ignored: Vec<String>,
}

impl Notification {
    /// Parses a datagram. Lines without `=` and unknown keys go to `ignored`; a bad value for a
    /// known key does too, and leaves the field unset.
    #[must_use]
    pub fn parse(data: &[u8]) -> Notification {
        let mut n = Notification::default();
        for line in String::from_utf8_lossy(data).split('\n') {
            if line.is_empty() {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                n.ignored.push(line.to_string());
                continue;
            };
            let known = match key {
                "READY" => flag(value, &mut n.ready),
                "RELOADING" => flag(value, &mut n.reloading),
                "STOPPING" => flag(value, &mut n.stopping),
                "FDSTORE" => flag(value, &mut n.fdstore),
                "FDSTOREREMOVE" => flag(value, &mut n.fdstore_remove),
                "BARRIER" => flag(value, &mut n.barrier),
                "FDPOLL" => match value {
                    "0" => {
                        n.fdpoll_off = true;
                        true
                    }
                    // The default, spelled out.
                    "1" => true,
                    _ => false,
                },
                "STATUS" => set(&mut n.status, Some(value.to_string())),
                "BUSERROR" => set(&mut n.bus_error, Some(value.to_string())),
                "FDNAME" => set(&mut n.fdname, Some(value.to_string())),
                "MAINPID" => set(&mut n.main_pid, value.parse().ok().filter(|p| *p > 0)),
                "ERRNO" => set(&mut n.errno, value.parse().ok().filter(|e| *e >= 0)),
                "EXIT_STATUS" => set(&mut n.exit_status, value.parse().ok()),
                "MONOTONIC_USEC" => set(&mut n.monotonic_usec, value.parse().ok()),
                "EXTEND_TIMEOUT_USEC" => set(&mut n.extend_timeout, usec(value)),
                "WATCHDOG_USEC" => set(&mut n.watchdog_usec, usec(value)),
                "WATCHDOG" => match value {
                    "1" => set(&mut n.watchdog, Some(Watchdog::Ping)),
                    "trigger" => set(&mut n.watchdog, Some(Watchdog::Trigger)),
                    _ => false,
                },
                _ => false,
            };
            if !known {
                n.ignored.push(line.to_string());
            }
        }
        n
    }
}

/// `KEY=1` sets a flag; any other value is not understood.
fn flag(value: &str, field: &mut bool) -> bool {
    if value == "1" {
        *field = true;
        true
    } else {
        false
    }
}

/// Sets `field` if `value` parsed; reports whether it did.
fn set<T>(field: &mut Option<T>, value: Option<T>) -> bool {
    match value {
        Some(v) => {
            *field = Some(v);
            true
        }
        None => false,
    }
}

/// A plain number of microseconds, as the `*_USEC` keys carry.
fn usec(value: &str) -> Option<Duration> {
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    time::parse_usec(value).ok().flatten()
}

/// One received message and who sent it.
#[derive(Debug)]
pub struct Received {
    /// The sender's pid, from the kernel. `None` if the kernel didn't say, which a message on a
    /// [`NotifySocket`] shouldn't be.
    pub pid: Option<u32>,
    pub uid: Option<u32>,
    pub notification: Notification,
    pub fds: Vec<OwnedFd>,
}

/// The manager's end of `$NOTIFY_SOCKET`: a datagram socket that passes senders' credentials.
#[derive(Debug)]
pub struct NotifySocket {
    socket: UnixDatagram,
    path: PathBuf,
}

impl NotifySocket {
    /// Binds a socket at `path`, replacing a stale socket file left there, and asks the kernel for
    /// every sender's credentials.
    ///
    /// # Errors
    ///
    /// Binding or setting `SO_PASSCRED` failing, including when something other than a socket is
    /// at `path`: only a socket is replaced.
    pub fn bind(path: &Path) -> io::Result<NotifySocket> {
        if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) {
            std::fs::remove_file(path)?;
        }
        let socket = UnixDatagram::bind(path)?;
        sockopt::set_socket_passcred(&socket, true)?;
        Ok(NotifySocket {
            socket,
            path: path.to_path_buf(),
        })
    }

    /// What services get as `$NOTIFY_SOCKET`.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Makes [`NotifySocket::recv`] return `WouldBlock` instead of waiting.
    ///
    /// # Errors
    ///
    /// As [`UnixDatagram::set_nonblocking`].
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.socket.set_nonblocking(nonblocking)
    }

    /// Receives one message. A message longer than [`MAX_MESSAGE`] is dropped and the next one
    /// read, as is one whose descriptors didn't fit (they are closed).
    ///
    /// # Errors
    ///
    /// The receive failing, including `WouldBlock` on a non-blocking socket with nothing queued.
    pub fn recv(&self) -> io::Result<Received> {
        loop {
            let mut data = [0u8; MAX_MESSAGE];
            let mut space =
                [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS), ScmCredentials(1))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let msg = recvmsg(
                &self.socket,
                &mut [IoSliceMut::new(&mut data)],
                &mut control,
                RecvFlags::CMSG_CLOEXEC,
            )?;
            let mut received = Received {
                pid: None,
                uid: None,
                notification: Notification::default(),
                fds: Vec::new(),
            };
            for message in control.drain() {
                match message {
                    RecvAncillaryMessage::ScmCredentials(cred) => {
                        received.pid = u32::try_from(cred.pid.as_raw_nonzero().get()).ok();
                        received.uid = Some(cred.uid.as_raw());
                    }
                    RecvAncillaryMessage::ScmRights(fds) => received.fds.extend(fds),
                    _ => {}
                }
            }
            // Dropping `received` closes any descriptors that did arrive.
            if msg.flags.contains(ReturnFlags::TRUNC) || msg.flags.contains(ReturnFlags::CTRUNC) {
                continue;
            }
            received.notification = Notification::parse(&data[..msg.bytes]);
            return Ok(received);
        }
    }
}

impl AsFd for NotifySocket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }
}

impl Drop for NotifySocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::testdir::TempDir;
    use rustix::net::{sendmsg, SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
    use std::io::IoSlice;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn parses_every_key() {
        let n = Notification::parse(
            b"READY=1\nRELOADING=1\nSTOPPING=1\nSTATUS=Serving 3 clients\nMAINPID=4242\nERRNO=2\n\
              BUSERROR=org.example.Error\nEXIT_STATUS=3\nMONOTONIC_USEC=123\nEXTEND_TIMEOUT_USEC=5000000\n\
              WATCHDOG=1\nWATCHDOG_USEC=20000000\nFDSTORE=1\nFDSTOREREMOVE=1\nFDNAME=listen\nFDPOLL=0\nBARRIER=1\n",
        );
        assert_eq!(
            n,
            Notification {
                ready: true,
                reloading: true,
                stopping: true,
                status: Some("Serving 3 clients".into()),
                main_pid: Some(4242),
                errno: Some(2),
                bus_error: Some("org.example.Error".into()),
                exit_status: Some(3),
                monotonic_usec: Some(123),
                extend_timeout: Some(Duration::from_secs(5)),
                watchdog: Some(Watchdog::Ping),
                watchdog_usec: Some(Duration::from_secs(20)),
                fdstore: true,
                fdstore_remove: true,
                fdname: Some("listen".into()),
                fdpoll_off: true,
                barrier: true,
                ignored: Vec::new(),
            }
        );
        assert_eq!(
            Notification::parse(b"WATCHDOG=trigger").watchdog,
            Some(Watchdog::Trigger)
        );
    }

    #[test]
    fn descriptor_names() {
        assert!(fd_name_is_valid("listen-1 _.x"));
        assert!(fd_name_is_valid(""));
        assert!(fd_name_is_valid(&"a".repeat(255)));
        assert!(!fd_name_is_valid(&"a".repeat(256)));
        assert!(!fd_name_is_valid("a:b"));
        assert!(!fd_name_is_valid("tab\t"));
        assert!(!fd_name_is_valid("del\u{7f}"));
        assert!(!fd_name_is_valid("caf\u{e9}"));
    }

    #[test]
    fn fdpoll_is_off_only_for_zero() {
        assert!(Notification::parse(b"FDPOLL=0").fdpoll_off);
        let on = Notification::parse(b"FDPOLL=1");
        assert!(!on.fdpoll_off);
        assert_eq!(on.ignored, [] as [String; 0]);
        let bad = Notification::parse(b"FDPOLL=off");
        assert!(!bad.fdpoll_off);
        assert_eq!(bad.ignored, ["FDPOLL=off"]);
    }

    #[test]
    fn ignores_what_it_does_not_understand() {
        let n = Notification::parse(
            b"READY=0\nno equals\nX_CUSTOM=1\nMAINPID=0\nMAINPID=abc\nERRNO=-1\nWATCHDOG=2\nEXTEND_TIMEOUT_USEC=5s\nSTATUS=\n\n",
        );
        assert!(!n.ready);
        assert_eq!(n.main_pid, None);
        assert_eq!(n.errno, None);
        assert_eq!(n.watchdog, None);
        assert_eq!(n.extend_timeout, None);
        // An empty STATUS= is a status: it clears the old one.
        assert_eq!(n.status, Some(String::new()));
        assert_eq!(
            n.ignored,
            [
                "READY=0",
                "no equals",
                "X_CUSTOM=1",
                "MAINPID=0",
                "MAINPID=abc",
                "ERRNO=-1",
                "WATCHDOG=2",
                "EXTEND_TIMEOUT_USEC=5s"
            ]
        );
        // Later assignments win.
        assert_eq!(
            Notification::parse(b"STATUS=a\nSTATUS=b").status.as_deref(),
            Some("b")
        );
        assert_eq!(Notification::parse(b"\xffREADY=1").ignored.len(), 1);
    }

    #[test]
    fn receives_with_the_senders_credentials_and_descriptors() {
        let t = TempDir::new();
        let path = t.path().join("notify");
        // A socket left at the path is replaced.
        drop(UnixDatagram::bind(&path).unwrap());
        let socket = NotifySocket::bind(&path).unwrap();
        assert_eq!(socket.path(), path);

        let client = UnixDatagram::unbound().unwrap();
        client.send_to(b"READY=1\nSTATUS=up", &path).unwrap();
        let r = socket.recv().unwrap();
        assert_eq!(r.pid, Some(std::process::id()));
        assert_eq!(r.uid, Some(std::fs::metadata(&path).unwrap().uid()));
        assert!(r.notification.ready);
        assert_eq!(r.notification.status.as_deref(), Some("up"));
        assert!(r.fds.is_empty());

        // A descriptor sent with FDSTORE=1 arrives.
        client.connect(&path).unwrap();
        let (keep, _other) = UnixDatagram::pair().unwrap();
        let fds = [keep.as_fd()];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
        sendmsg(
            &client,
            &[IoSlice::new(b"FDSTORE=1\nFDNAME=x")],
            &mut control,
            SendFlags::empty(),
        )
        .unwrap();
        let r = socket.recv().unwrap();
        assert!(r.notification.fdstore);
        assert_eq!(r.fds.len(), 1);
        let flags = rustix::io::fcntl_getfd(&r.fds[0]).unwrap();
        assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));

        // An oversized message is dropped; the next one is read.
        socket.set_nonblocking(true).unwrap();
        client.send(&vec![b'A'; MAX_MESSAGE + 1]).unwrap();
        client.send(b"STOPPING=1").unwrap();
        assert!(socket.recv().unwrap().notification.stopping);
        // So is one with more descriptors than fit; one with the most that are sure to fit is read.
        let many: Vec<_> = (0..64).map(|_| keep.as_fd()).collect();
        for count in [many.len(), MAX_FDS] {
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(64))];
            let mut control = SendAncillaryBuffer::new(&mut space);
            assert!(control.push(SendAncillaryMessage::ScmRights(&many[..count])));
            sendmsg(
                &client,
                &[IoSlice::new(b"FDSTORE=1")],
                &mut control,
                SendFlags::empty(),
            )
            .unwrap();
        }
        assert_eq!(socket.recv().unwrap().fds.len(), MAX_FDS);
        // A message of exactly the largest size is read.
        let mut largest = b"STATUS=".to_vec();
        largest.resize(MAX_MESSAGE, b'x');
        client.send(&largest).unwrap();
        let status = socket.recv().unwrap().notification.status.unwrap();
        assert_eq!(status.len(), MAX_MESSAGE - "STATUS=".len());
        assert_eq!(socket.recv().unwrap_err().kind(), io::ErrorKind::WouldBlock);
        let _ = socket.as_fd();

        drop(socket);
        assert!(!path.exists(), "the socket file goes with the socket");
    }

    #[test]
    fn bind_replaces_only_a_socket() {
        let t = TempDir::new();
        // A directory at the path is not replaced.
        let dir = t.path().join("a-directory");
        std::fs::create_dir(&dir).unwrap();
        assert!(NotifySocket::bind(&dir).is_err());
        // Nor is anything else that isn't a socket.
        let file = t.path().join("a-file");
        std::fs::write(&file, "keep").unwrap();
        assert!(NotifySocket::bind(&file).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
        // Nothing at the path is the usual case.
        let fresh = t.path().join("fresh");
        assert_eq!(NotifySocket::bind(&fresh).unwrap().path(), fresh);
        assert!(NotifySocket::bind(&t.path().join("missing/notify")).is_err());
    }
}
