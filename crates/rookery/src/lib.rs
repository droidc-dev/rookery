//! Rookery, droidc's systemd stand-in (`docs/design/systemd-standin.md`).
//!
//! This crate is the part of the stand-in that has nothing to do with Android: it reads an image's
//! own unit files the way systemd documents (`systemd.syntax(7)`, `systemd.unit(5)`), so the manager
//! built on it runs what the distro describes instead of a list hard-wired into droidc.
//!
//! Everything here is written from systemd's manual pages and D-Bus documentation, not from systemd's
//! source, so the crate stays MIT like the rest of droidc.
//!
//! This first part is the unit loader:
//!
//! - [`syntax`]: the INI-like file format.
//! - [`name`]: unit names, templates, instances and `systemd-escape` rules.
//! - [`paths`]: the unit search path for the system and user instances, with droidc's own units.
//! - [`loader`]: finding a unit's fragment, aliases, masks, drop-ins and `.wants/` directories.
//! - [`specifier`]: `%n`, `%i` and the other specifiers.
//! - [`condition`]: `Condition*=` and `Assert*=`.
//! - [`graph`]: the units a start reaches and their relationships, with default dependencies.
//! - [`service`]: a service's `[Service]` and exec settings, typed, for the supervisor.
//! - [`lifecycle`]: one service's states, from its settings, as a state machine without I/O.
//! - [`limits`]: a unit's limits on its jobs (`JobTimeoutSec=`) and starts (`StartLimitBurst=`).
//! - [`notify`]: the `sd_notify` socket and its messages.
//! - [`fdstore`]: the descriptors a service stored with `FDSTORE=1`, for its next start.
//! - [`time`]: time spans (`5s`, `1min 30s`, `infinity`).
//! - [`calendar`]: calendar events (`Mon..Fri 09:00`, `daily`) and when one next elapses.
//! - [`timer`]: a timer's `[Timer]` settings, typed, and when it next elapses.
//! - [`tz`]: the system's time zone, for calendar events in local time.
//! - [`job`]: the jobs a start or stop request becomes, and their order.
//! - [`exec`]: what one `Exec*=` command runs as, and starting it.
//! - [`executor`]: runs the planned jobs by unit type, driving each service's lifecycle.
//! - [`runner`]: the executor connected to real processes, the notify socket and timers.
//! - [`track`]: which processes belong to which unit, without cgroups, and signalling them.
//! - [`options`]: which settings the stand-in honours, and a notice for every one it doesn't.
//! - [`sysusers`]: which `sysusers.d(5)` files apply.
//! - [`tmpfiles`]: which `tmpfiles.d(5)` files apply, merged for the image's own `systemd-tmpfiles`.
//! - [`tmpfiles_plan`], [`tmpfiles_apply`]: what `systemd-tmpfiles --create`, `--remove` and `--boot` do with
//!   those files, as a plan and under a guest root.

pub mod calendar;
pub mod condition;
pub mod exec;
pub mod executor;
pub mod fdstore;
pub mod graph;
pub mod job;
pub mod lifecycle;
pub mod limits;
pub mod loader;
pub mod name;
pub mod notify;
pub mod options;
pub mod paths;
pub mod runner;
pub mod service;
pub mod specifier;
pub mod syntax;
pub mod sysusers;
pub mod time;
pub mod timer;
pub mod tmpfiles;
pub mod tmpfiles_apply;
pub mod tmpfiles_plan;
pub mod track;
pub mod tz;

pub use loader::{LoadState, LoadedUnit, Loader};
pub use name::{UnitName, UnitType};
pub use options::Notice;
pub use paths::{Scope, SearchPath};
