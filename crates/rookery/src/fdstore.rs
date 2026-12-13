//! A service's file descriptor store (`systemd.service(5)`, `FileDescriptorStoreMax=`; `sd_notify(3)`,
//! `FDSTORE=1`): the descriptors the manager keeps for a service between its runs, and hands to the
//! next `ExecStart=` as `$LISTEN_FDS` from fd 3 on (`sd_listen_fds(3)`).
//!
//! The lifecycle decides what is stored, removed and released and when
//! ([`crate::lifecycle::FdStoreOp`]); this holds the descriptors, so it is part of the runner's side
//! of the split, not the engine's. What it settles itself is what `systemd` settles in its store:
//!
//! - a descriptor is refused, and closed, once [`FdStore::len`] has reached the limit (nothing is
//!   evicted);
//! - the same open file isn't stored twice, the first name staying (systemd compares open file
//!   descriptions with `kcmp(2)`, which isn't available everywhere this runs; two descriptors count
//!   as the same here when they have the same device, inode and status flags, which also merges two
//!   separate opens of one file, and never merges character and block devices);
//! - the newest message's descriptors come first, so its first is fd 3, in the order they were
//!   sent (systemd lists the descriptors of one message in no defined order);
//! - unless the sender asked for `FDPOLL=0`, a descriptor whose peer hangs up (a socket, a pipe)
//!   is dropped ([`FdStore::drop_hung_up`]).

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use rustix::event::{poll, PollFd, PollFlags};
use rustix::fs::{fcntl_getfl, fstat, FileType};

/// One stored descriptor.
#[derive(Debug)]
struct Stored {
    name: String,
    fd: OwnedFd,
    /// Dropped when the peer hangs up.
    poll: bool,
}

/// The descriptors stored for one service, newest first.
#[derive(Debug, Default)]
pub struct FdStore {
    entries: Vec<Stored>,
}

impl FdStore {
    #[must_use]
    pub fn new() -> FdStore {
        FdStore::default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The names, in the order the descriptors are passed on: `$LISTEN_FDNAMES`.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.name.clone()).collect()
    }

    /// The descriptors that [`FdStore::drop_hung_up`] watches, to wait on.
    pub fn pollable(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        self.entries.iter().filter(|e| e.poll).map(|e| e.fd.as_fd())
    }

    /// The descriptors, in the order of [`FdStore::names`]: fd 3, 4, ...
    pub fn fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        self.entries.iter().map(|e| e.fd.as_fd())
    }

    /// Stores `fds` under `name`, unless the store already holds `max` descriptors or the same
    /// open file. Returns the descriptors that were refused or already there, to be closed (they
    /// are dropped here as well; this is only so a caller can say how many).
    pub fn add(&mut self, fds: Vec<OwnedFd>, name: &str, poll: bool, max: usize) -> usize {
        let mut refused = 0;
        // The message's descriptors go in front of the older ones, in the order they were sent.
        let mut at = 0;
        for fd in fds {
            if self.entries.len() >= max || self.holds(&fd) {
                refused += 1;
                continue;
            }
            self.entries.insert(
                at,
                Stored {
                    name: name.to_string(),
                    fd,
                    poll,
                },
            );
            at += 1;
        }
        refused
    }

    /// Drops every descriptor stored under `name` (`FDSTOREREMOVE=1`), and returns how many.
    pub fn remove(&mut self, name: &str) -> usize {
        let before = self.entries.len();
        self.entries.retain(|e| e.name != name);
        before - self.entries.len()
    }

    /// Drops everything: the store is released.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Drops the descriptors whose peer hung up or that report an error, unless they were stored
    /// with `FDPOLL=0`, and returns their names.
    pub fn drop_hung_up(&mut self) -> Vec<String> {
        let pollable: Vec<usize> = (0..self.entries.len())
            .filter(|i| self.entries[*i].poll)
            .collect();
        if pollable.is_empty() {
            return Vec::new();
        }
        // No events asked for: `poll` reports hangups and errors anyway.
        let mut fds: Vec<PollFd<'_>> = pollable
            .iter()
            .map(|i| PollFd::new(&self.entries[*i].fd, PollFlags::empty()))
            .collect();
        let timeout = rustix::event::Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if poll(&mut fds, Some(&timeout)).is_err() {
            return Vec::new();
        }
        let hung: Vec<usize> = pollable
            .iter()
            .zip(&fds)
            // Nothing was asked for, so whatever is reported is a hangup or an error.
            .filter(|(_, fd)| !fd.revents().is_empty())
            .map(|(i, _)| *i)
            .collect();
        let mut names = Vec::new();
        for i in hung.into_iter().rev() {
            names.push(self.entries.remove(i).name);
        }
        names.reverse();
        names
    }

    /// Whether `fd` is an open file the store holds already.
    fn holds(&self, fd: &OwnedFd) -> bool {
        self.entries.iter().any(|e| same_file(&e.fd, fd))
    }
}

/// Whether two descriptors are, as far as `fstat(2)` and `fcntl(2)` can tell, one open file.
fn same_file(a: &OwnedFd, b: &OwnedFd) -> bool {
    let (Ok(a_stat), Ok(b_stat)) = (fstat(a), fstat(b)) else {
        return false;
    };
    let kind = FileType::from_raw_mode(a_stat.st_mode);
    if matches!(kind, FileType::CharacterDevice | FileType::BlockDevice)
        || anonymous(a)
        || anonymous(b)
    {
        return false;
    }
    a_stat.st_dev == b_stat.st_dev
        && a_stat.st_ino == b_stat.st_ino
        && fcntl_getfl(a).ok() == fcntl_getfl(b).ok()
}

/// Whether `fd` is an anonymous inode (an eventfd, epoll, timerfd, signalfd, ...): those report
/// one device and inode between them, so they can't be told apart. Also true when that can't be
/// found out (no `/proc`), so as to store rather than wrongly merge.
fn anonymous(fd: &OwnedFd) -> bool {
    std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).map_or(true, |target| {
        target.to_string_lossy().starts_with("anon_inode:")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::testdir::TempDir;
    use std::fs::{File, OpenOptions};
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    fn file(path: &std::path::Path) -> OwnedFd {
        OwnedFd::from(File::open(path).unwrap())
    }

    fn dup(fd: &OwnedFd) -> OwnedFd {
        fd.try_clone().unwrap()
    }

    /// Three different files in a directory.
    fn three() -> (TempDir, [OwnedFd; 3]) {
        let dir = TempDir::new();
        let files = ["a", "b", "c"].map(|n| file(&dir.write(n, n)));
        (dir, files)
    }

    /// The names dropped as hung up, once `count` have been: a process forked by another test
    /// may hold a peer open for a moment.
    fn hung_up(store: &mut FdStore, count: usize) -> Vec<String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut names = Vec::new();
        while names.len() < count && std::time::Instant::now() < deadline {
            let mut more = store.drop_hung_up();
            // Each call lists its own in the store's order; later calls are older entries only
            // if they hung up later, so keep the store's order across calls.
            names.append(&mut more);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        names
    }

    #[test]
    fn the_newest_descriptor_comes_first_and_names_follow_them() {
        let (_dir, [a, b, c]) = three();
        let mut store = FdStore::new();
        assert!(store.is_empty());
        assert_eq!(store.add(vec![a], "one", true, 8), 0);
        assert_eq!(store.add(vec![b, c], "two", true, 8), 0);
        assert_eq!(store.len(), 3);
        assert_eq!(store.names(), ["two", "two", "one"]);
        assert_eq!(store.fds().count(), 3);
    }

    #[test]
    fn a_full_store_refuses_and_keeps_what_it_has() {
        let (_dir, [a, b, c]) = three();
        let mut store = FdStore::new();
        assert_eq!(store.add(vec![a], "one", true, 2), 0);
        assert_eq!(store.add(vec![b], "two", true, 2), 0);
        assert_eq!(store.add(vec![c], "three", true, 2), 1);
        assert_eq!(store.names(), ["two", "one"]);
        // A limit of zero keeps nothing; one message may fill the rest and be cut off.
        let mut none = FdStore::new();
        let (_dir, [a, ..]) = three();
        assert_eq!(none.add(vec![a], "x", true, 0), 1);
        assert!(none.is_empty());
        let mut some = FdStore::new();
        let (_dir, [a, b, c]) = three();
        assert_eq!(some.add(vec![a, b, c], "x", true, 2), 1);
        assert_eq!(some.len(), 2);
    }

    #[test]
    fn the_same_open_file_is_stored_once_under_its_first_name() {
        let (dir, [a, b, _]) = three();
        let mut store = FdStore::new();
        assert_eq!(store.add(vec![dup(&a)], "first", true, 8), 0);
        assert_eq!(store.add(vec![dup(&a)], "second", true, 8), 1);
        assert_eq!(store.names(), ["first"]);
        // Another file is another entry.
        assert_eq!(store.add(vec![b], "other", true, 8), 0);
        assert_eq!(store.names(), ["other", "first"]);
        // Same inode, different status flags (read-only against append): not the same open file.
        let appending = OwnedFd::from(
            OpenOptions::new()
                .append(true)
                .open(dir.path().join("a"))
                .unwrap(),
        );
        assert_eq!(store.add(vec![appending], "append", true, 8), 0);
        assert_eq!(store.len(), 3);
    }

    #[test]
    fn anonymous_inodes_are_never_taken_for_one_another() {
        use rustix::event::{eventfd, EventfdFlags};
        let mut store = FdStore::new();
        let one = eventfd(0, EventfdFlags::CLOEXEC).unwrap();
        let two = eventfd(0, EventfdFlags::CLOEXEC).unwrap();
        assert_eq!(store.add(vec![one, two], "events", false, 8), 0);
        assert_eq!(store.len(), 2);
    }

    #[test]
    fn one_messages_descriptors_keep_their_order_and_come_before_older_ones() {
        let (_dir, [a, b, c]) = three();
        let raw = |f: &OwnedFd| f.as_raw_fd();
        let (a_raw, b_raw, c_raw) = (raw(&a), raw(&b), raw(&c));
        let mut store = FdStore::new();
        store.add(vec![a], "old", true, 8);
        store.add(vec![b, c], "new", true, 8);
        let order: Vec<i32> = store.fds().map(|f| f.as_raw_fd()).collect();
        assert_eq!(order, [b_raw, c_raw, a_raw]);
        assert_eq!(store.names(), ["new", "new", "old"]);
    }

    #[test]
    fn devices_are_never_taken_for_one_another() {
        let mut store = FdStore::new();
        let null = || OwnedFd::from(File::open("/dev/null").unwrap());
        assert_eq!(store.add(vec![null(), null()], "null", true, 8), 0);
        assert_eq!(store.len(), 2);
    }

    #[test]
    fn remove_drops_every_descriptor_of_a_name() {
        let (_dir, [a, b, c]) = three();
        let mut store = FdStore::new();
        store.add(vec![a, b], "x", true, 8);
        store.add(vec![c], "y", true, 8);
        assert_eq!(store.remove("nothing"), 0);
        assert_eq!(store.remove("x"), 2);
        assert_eq!(store.names(), ["y"]);
        store.clear();
        assert!(store.is_empty());
    }

    #[test]
    fn a_hung_up_peer_is_dropped_unless_polling_was_turned_off() {
        let mut store = FdStore::new();
        let (kept, kept_peer) = UnixStream::pair().unwrap();
        let (polled, polled_peer) = UnixStream::pair().unwrap();
        let (unpolled, unpolled_peer) = UnixStream::pair().unwrap();
        store.add(vec![kept.into()], "alive", true, 8);
        store.add(vec![polled.into()], "polled", true, 8);
        store.add(vec![unpolled.into()], "unpolled", false, 8);
        assert_eq!(store.drop_hung_up(), [] as [String; 0]);
        assert_eq!(store.len(), 3);
        polled_peer.shutdown(Shutdown::Both).unwrap();
        drop(polled_peer);
        drop(unpolled_peer);
        assert_eq!(hung_up(&mut store, 1), ["polled"]);
        assert_eq!(store.names(), ["unpolled", "alive"]);
        drop(kept_peer);
        assert_eq!(hung_up(&mut store, 1), ["alive"]);
        assert_eq!(store.names(), ["unpolled"]);
    }

    #[test]
    fn several_hung_up_descriptors_are_dropped_together_in_order() {
        let mut store = FdStore::new();
        let (a, a_peer) = UnixStream::pair().unwrap();
        let (b, b_peer) = UnixStream::pair().unwrap();
        let (c, _c_peer) = UnixStream::pair().unwrap();
        store.add(vec![a.into()], "a", true, 8);
        store.add(vec![b.into()], "b", true, 8);
        store.add(vec![c.into()], "c", true, 8);
        drop(a_peer);
        drop(b_peer);
        let mut names = hung_up(&mut store, 2);
        names.sort();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(store.names(), ["c"]);
    }
}
