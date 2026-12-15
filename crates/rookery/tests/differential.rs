//! The differential test (#9): small cases run under rookery's runner and under real systemd in a
//! container, compared on a normalized trace.
//!
//! Each case is a `tests/differential/<case>.case` file: unit files and a script, in sections that
//! start with `--- <unit name>` and `--- script`. In the units `@LOG@` is a file the commands append
//! to (`echo "%n start" >> @LOG@`) and `@DIR@` a scratch directory. The script's commands:
//!
//! - `start U`, `stop U`, `restart U`, `try-restart U`, `reload U`, `reload-or-restart U`: the
//!   job, waited for as `systemctl` waits for it;
//! - `no-block <job> U`: one of those jobs, queued without waiting for it (`systemctl --no-block`);
//! - `reset-failed U`;
//! - `settle`: until no job is queued, then 300ms more;
//! - `sleep <ms>`;
//! - `checkpoint`: records what happened since the last one.
//!
//! An optional `--- host` section sets the state the conditions look at, on both sides: `first-boot
//! yes|no` (the marker `/run/systemd/first-boot`) and `stamp <dir> <when>` (the stamp `<dir>/.updated`,
//! `<dir>` being `/etc` or `/var`) with `<when>` one of `missing`, `older`, `older-1ns`, `equal`,
//! `newer-1ns`, `newer`, set against `/usr`'s modification time. In the container the files are changed
//! in place; rookery gets a root of its own in the case's directory, with a `/usr` and the same files.
//!
//! A checkpoint's trace is a set of lines:
//!
//! - `job <unit> <type> <result>`: each job of the case's units that finished (systemd's from the
//!   journal's `JOB_RESULT=`), sorted;
//! - `order <n> <line>`: the lines the commands appended to `@LOG@`, numbered across the case, so
//!   the order of starts and stops and what `OnFailure=`/`OnSuccess=`/`Upholds=` ran is compared
//!   through side effects that don't depend on timing;
//! - `state <unit> <ActiveState> <SubState> [<Result> <NRestarts>]`: every unit of the case, the
//!   last two for services only, sorted.
//!
//! The transient `ActiveState` sequence between checkpoints isn't compared yet.
//!
//! systemd's traces are recorded into `tests/differential/<case>.systemd` and checked in, so the
//! comparison in `rookery_matches_systemd` needs no container. Where rookery differs on purpose, or
//! by a known bug with an issue, the difference is listed in
//! `tests/differential/allowed-differences`; any other difference fails, and so does an entry that
//! no longer matches one.
//!
//! `systemd_matches_recording` runs the cases under real systemd and compares them with the
//! recordings. It only runs with `ROOKERY_DIFF_SYSTEMD=1`, in a throwaway container (never on the
//! host), from the image `tests/differential/Containerfile` builds:
//!
//! ```sh
//! podman build -t localhost/rookery-differential-systemd crates/rookery/tests/differential
//! ROOKERY_DIFF_SYSTEMD=1 cargo test -p rookery --test differential -- --nocapture
//! ```
//!
//! `ROOKERY_DIFF_BLESS=1` writes the recordings instead (for a new or changed case);
//! `ROOKERY_DIFF_PODMAN` is the podman command (`podman` by default; `distrobox-host-exec podman`
//! inside a distrobox), `ROOKERY_DIFF_IMAGE` the image and `ROOKERY_DIFF_CASE` runs one case.
//!
//! Its own test binary, because it makes the process a child subreaper, which is process-wide.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rookery::condition::Host;
use rookery::graph::DependencyGraph;
use rookery::job::{JobMode, JobType};
use rookery::lifecycle::ActiveState;
use rookery::paths::{Scope, SearchPath};
use rookery::runner::{Runner, RunnerConfig};
use rookery::specifier::SpecContext;
use rookery::track::become_subreaper;
use rookery::{Loader, UnitName};

/// How long `settle` waits after the last job.
const QUIET: Duration = Duration::from_millis(300);
/// How long a job or `settle` may take before the case fails.
const JOB_DEADLINE: Duration = Duration::from_secs(30);
const DEFAULT_IMAGE: &str = "localhost/rookery-differential-systemd";

fn cases_dir() -> PathBuf {
    // The Android job runs this binary on a device, where the build machine's manifest directory
    // doesn't exist, and copies the cases there.
    match std::env::var_os("ROOKERY_DIFF_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/differential"),
    }
}

#[derive(Clone, Debug)]
enum Cmd {
    /// The job, and whether to wait for it.
    Job(JobType, String, bool),
    ResetFailed(String),
    Settle,
    Sleep(Duration),
    Checkpoint,
}

/// The state a case's conditions look at (`--- host`).
#[derive(Debug, Default)]
struct HostState {
    first_boot: bool,
    /// `/etc` or `/var`, and the offset of its stamp from `/usr`'s modification time in
    /// nanoseconds; `None` for no stamp.
    stamps: Vec<(String, Option<i64>)>,
}

impl HostState {
    fn parse(case: &str, body: &str) -> HostState {
        let mut out = HostState::default();
        for line in body.lines().map(str::trim).filter(|l| !l.is_empty()) {
            match line.split_whitespace().collect::<Vec<_>>().as_slice() {
                ["first-boot", v] => out.first_boot = *v == "yes",
                ["stamp", dir @ ("/etc" | "/var"), when] => {
                    let offset = match *when {
                        "missing" => None,
                        "older" => Some(-100_000_000_000),
                        "older-1ns" => Some(-1),
                        "equal" => Some(0),
                        "newer-1ns" => Some(1),
                        "newer" => Some(100_000_000_000),
                        _ => panic!("{case}: bad stamp: {line}"),
                    };
                    out.stamps.push(((*dir).to_string(), offset));
                }
                _ => panic!("{case}: bad host line: {line}"),
            }
        }
        out
    }

    /// The shell lines that put the state in the container, after `U` is `/usr`'s modification time.
    fn shell(&self) -> String {
        let mut s = String::from(
            "usr=$(stat -c %.9Y /usr)\nusr_ns=$(( ${usr%.*} * 1000000000 + 10#${usr#*.} ))\n",
        );
        for (dir, offset) in &self.stamps {
            let file = quote(&format!("{dir}/.updated"));
            match offset {
                None => s.push_str(&format!("rm -f {file}\n")),
                Some(o) => s.push_str(&format!(
                    "at=$(( usr_ns + ({o}) )); : > {file}; touch -d \"@$(( at / 1000000000 )).$(printf %09d $(( at % 1000000000 )))\" {file}\n"
                )),
            }
        }
        s.push_str(if self.first_boot {
            "mkdir -p /run/systemd; : > /run/systemd/first-boot\n"
        } else {
            "rm -f /run/systemd/first-boot\n"
        });
        s
    }

    /// Makes the same state in a guest root of its own, and returns it.
    fn root(&self, dir: &Path) -> PathBuf {
        use std::time::{Duration, SystemTime};
        let root = dir.join("root");
        let usr = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        std::fs::create_dir_all(root.join("usr")).unwrap();
        for (d, offset) in &self.stamps {
            let Some(offset) = offset else { continue };
            let file = root.join(d.trim_start_matches('/')).join(".updated");
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let at = if *offset < 0 {
                usr - Duration::from_nanos(offset.unsigned_abs())
            } else {
                usr + Duration::from_nanos(offset.unsigned_abs())
            };
            let f = std::fs::File::create(&file).unwrap();
            f.set_modified(at).unwrap();
        }
        std::fs::File::open(root.join("usr"))
            .unwrap()
            .set_modified(usr)
            .unwrap();
        if self.first_boot {
            std::fs::create_dir_all(root.join("run/systemd")).unwrap();
            std::fs::write(root.join("run/systemd/first-boot"), "").unwrap();
        }
        root
    }
}

#[derive(Debug)]
struct Case {
    name: String,
    /// Unit name and file, in the case's order.
    units: Vec<(String, String)>,
    host: HostState,
    script: Vec<Cmd>,
}

impl Case {
    fn parse(name: &str, text: &str) -> Case {
        let mut sections: Vec<(String, String)> = Vec::new();
        for line in text.lines() {
            if let Some(header) = line.strip_prefix("--- ") {
                sections.push((header.trim().to_string(), String::new()));
            } else if let Some((_, body)) = sections.last_mut() {
                body.push_str(line);
                body.push('\n');
            } else {
                assert!(
                    line.is_empty() || line.starts_with('#'),
                    "{name}: text before the first section: {line}"
                );
            }
        }
        let mut units = Vec::new();
        let mut script = None;
        let mut host = HostState::default();
        for (header, body) in sections {
            if header == "script" {
                script = Some(parse_script(name, &body));
            } else if header == "host" {
                host = HostState::parse(name, &body);
            } else {
                UnitName::parse(&header)
                    .unwrap_or_else(|e| panic!("{name}: bad unit name {header}: {e:?}"));
                units.push((header, body));
            }
        }
        Case {
            name: name.to_string(),
            units,
            host,
            script: script.unwrap_or_else(|| panic!("{name}: no script section")),
        }
    }

    fn unit_names(&self) -> BTreeSet<&str> {
        self.units.iter().map(|(n, _)| n.as_str()).collect()
    }
}

fn parse_script(case: &str, body: &str) -> Vec<Cmd> {
    let mut out = Vec::new();
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        let job = |ty: &str| match ty {
            "start" => Some(JobType::Start),
            "stop" => Some(JobType::Stop),
            "restart" => Some(JobType::Restart),
            "try-restart" => Some(JobType::TryRestart),
            "reload" => Some(JobType::Reload),
            "reload-or-restart" => Some(JobType::ReloadOrRestart),
            _ => None,
        };
        let (block, rest) = match words.as_slice() {
            ["no-block", rest @ ..] => (false, rest),
            rest => (true, rest),
        };
        if let [ty, u] = rest {
            if let Some(ty) = job(ty) {
                out.push(Cmd::Job(ty, (*u).to_string(), block));
                continue;
            }
        }
        let cmd = match words.as_slice() {
            ["reset-failed", u] => Cmd::ResetFailed((*u).to_string()),
            ["settle"] => Cmd::Settle,
            ["sleep", ms] => Cmd::Sleep(Duration::from_millis(
                ms.parse()
                    .unwrap_or_else(|_| panic!("{case}: bad sleep: {line}")),
            )),
            ["checkpoint"] => Cmd::Checkpoint,
            _ => panic!("{case}: unknown script command: {line}"),
        };
        out.push(cmd);
    }
    out
}

fn load_cases() -> Vec<Case> {
    let only = std::env::var("ROOKERY_DIFF_CASE").ok();
    let mut paths: Vec<PathBuf> = std::fs::read_dir(cases_dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "case"))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|p| {
            let name = p.file_stem().unwrap().to_string_lossy().into_owned();
            Case::parse(&name, &std::fs::read_to_string(&p).unwrap())
        })
        .filter(|c| only.as_deref().is_none_or(|o| o == c.name))
        .collect()
}

/// A case's normalized trace: each checkpoint's lines, sorted.
type Trace = Vec<Vec<String>>;

fn render(trace: &Trace) -> String {
    let mut out = String::new();
    for (i, lines) in trace.iter().enumerate() {
        out.push_str(&format!("checkpoint {}\n", i + 1));
        for line in lines {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn parse_trace(text: &str) -> Trace {
    let mut trace: Trace = Vec::new();
    for line in text.lines() {
        if line.starts_with("checkpoint ") {
            trace.push(Vec::new());
        } else if !line.is_empty() {
            trace
                .last_mut()
                .expect("a trace line before the first checkpoint")
                .push(line.to_string());
        }
    }
    trace
}

/// Puts a checkpoint's lines in the trace's order: jobs, then the log, then states.
fn normalize(mut lines: Vec<String>) -> Vec<String> {
    let rank = |l: &str| match l.split(' ').next() {
        Some("job") => 0,
        Some("order") => 1,
        _ => 2,
    };
    let order_index = |l: &str| -> usize {
        l.split(' ')
            .nth(1)
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    };
    lines.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| order_index(a).cmp(&order_index(b)))
            .then_with(|| a.cmp(b))
    });
    lines.dedup();
    lines
}

fn order_lines(log: &[String], seen: &mut usize) -> Vec<String> {
    let out = log[*seen..]
        .iter()
        .enumerate()
        .map(|(i, l)| format!("order {} {l}", *seen + i + 1))
        .collect();
    *seen = log.len();
    out
}

// ---------------------------------------------------------------------------------------------
// rookery's side

/// The manager's environment block for the tests. The engine's default `$PATH` is systemd's
/// (`/usr/bin` and friends), which holds none of Android's tools (`sleep`, `touch`, `cut` are in
/// `/system/bin`), so on Android the tests give the manager a `$PATH` of its own (what a platform's
/// `DefaultEnvironment=` would set); elsewhere the block stays empty and the default applies.
fn manager_environment() -> Vec<(String, String)> {
    if cfg!(target_os = "android") {
        vec![("PATH".into(), "/system/bin:/system/xbin".into())]
    } else {
        Vec::new()
    }
}

fn n(s: &str) -> UnitName {
    UnitName::parse(s).unwrap()
}

/// Kills what a case's units left running, by pid, and removes its directory.
struct Guard {
    runner: Runner,
    units: Vec<UnitName>,
    dir: PathBuf,
}

impl Drop for Guard {
    fn drop(&mut self) {
        for unit in &self.units {
            for pid in self.runner.tracker().pids(unit) {
                let _ = self.runner.tracker().signal_pid(pid, 9);
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn step_for(r: &mut Runner, d: Duration) {
    let deadline = Instant::now() + d;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        r.step((deadline - now).min(Duration::from_millis(50)));
    }
}

fn step_until(r: &mut Runner, case: &str, what: &str, done: impl Fn(&Runner) -> bool) {
    let deadline = Instant::now() + JOB_DEADLINE;
    while !done(r) {
        assert!(
            Instant::now() < deadline,
            "{case}: timed out waiting for {what}: {:?}",
            r.take_log()
        );
        r.step(Duration::from_millis(50));
    }
}

fn state_line(r: &Runner, unit: &str) -> String {
    let name = n(unit);
    if let Some(s) = r.executor().service(&name) {
        return format!(
            "state {unit} {} {} {} {}",
            s.active_state().as_str(),
            s.state().as_str(),
            s.result().as_str(),
            s.restarts()
        );
    }
    let active = r.executor().active_state(&name);
    if unit.ends_with(".service") {
        // Never run: as systemd shows a loaded service that hasn't started.
        return format!("state {unit} {} dead success 0", active.as_str());
    }
    let sub = match active {
        ActiveState::Active => "active",
        ActiveState::Inactive => "dead",
        other => other.as_str(),
    };
    format!("state {unit} {} {sub}", active.as_str())
}

fn run_rookery(case: &Case) -> Trace {
    // Short enough for the notify socket's path.
    let dir =
        std::env::temp_dir().join(format!("rookery-diff-{}-{}", std::process::id(), case.name));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("units")).unwrap();
    let log = dir.join("log");
    std::fs::write(&log, "").unwrap();
    for (name, body) in &case.units {
        let body = body
            .replace("@LOG@", &log.display().to_string())
            .replace("@DIR@", &dir.display().to_string());
        std::fs::write(dir.join("units").join(name), body).unwrap();
    }

    let loader = Loader::new(SearchPath::from_dirs([dir.join("units")]));
    let first = n(&case.units[0].0);
    let config = RunnerConfig {
        scope: Scope::System,
        manager_environment: manager_environment(),
        process_environment: Vec::new(),
        home: None,
        shell: None,
        notify_socket: Some(dir.join("notify")),
        host: Host {
            root: Some(case.host.root(&dir)),
            ..Host::default()
        },
        facts: SpecContext::for_unit(first.clone(), Scope::System),
    };
    let runner = Runner::new(
        DependencyGraph::load(&loader, &first, Scope::System),
        config,
    )
    .unwrap();
    let mut guard = Guard {
        runner,
        units: case.units.iter().map(|(u, _)| n(u)).collect(),
        dir: dir.clone(),
    };
    for (unit, _) in &case.units[1..] {
        guard
            .runner
            .merge(DependencyGraph::load(&loader, &n(unit), Scope::System));
    }
    let r = &mut guard.runner;
    let units = case.unit_names();

    let mut trace = Vec::new();
    let mut jobs = Vec::new();
    let mut seen = 0;
    let collect = |r: &mut Runner, jobs: &mut Vec<String>| {
        for (job, result) in r.take_finished() {
            if units.contains(job.unit.to_string().as_str()) {
                jobs.push(format!("job {} {} {result}", job.unit, job.ty));
            }
        }
    };
    for cmd in &case.script {
        match cmd {
            Cmd::Job(ty, unit, block) => match r.request(&n(unit), *ty, JobMode::Replace) {
                Ok(_) if !block => {}
                Ok(queued) => {
                    let ids: Vec<u32> = queued
                        .iter()
                        .filter(|j| j.unit.to_string() == *unit)
                        .map(|j| j.id)
                        .collect();
                    step_until(r, &case.name, &format!("{ty} {unit}"), |r| {
                        r.executor().jobs().iter().all(|j| !ids.contains(&j.id))
                    });
                }
                Err(e) => jobs.push(format!("error {ty} {unit}: {e:?}")),
            },
            Cmd::ResetFailed(unit) => r.reset_failed(&n(unit)),
            Cmd::Settle => {
                step_until(r, &case.name, "the jobs to finish", Runner::is_idle);
                step_for(r, QUIET);
            }
            Cmd::Sleep(d) => step_for(r, *d),
            Cmd::Checkpoint => {
                collect(r, &mut jobs);
                let mut lines = std::mem::take(&mut jobs);
                let logged: Vec<String> = std::fs::read_to_string(&log)
                    .unwrap()
                    .lines()
                    .map(str::to_string)
                    .collect();
                lines.extend(order_lines(&logged, &mut seen));
                for unit in &units {
                    lines.push(state_line(r, unit));
                }
                trace.push(normalize(lines));
            }
        }
        collect(r, &mut jobs);
    }
    trace
}

// ---------------------------------------------------------------------------------------------
// systemd's side

fn podman_command() -> Vec<String> {
    std::env::var("ROOKERY_DIFF_PODMAN")
        .unwrap_or_else(|_| "podman".to_string())
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

fn podman(args: &[&str]) -> Command {
    let base = podman_command();
    let mut c = Command::new(&base[0]);
    c.args(&base[1..]).args(args);
    c
}

/// Single-quotes `s` for `sh`.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// How often the container script tries a journal read before giving up on the run.
const JOURNAL_ATTEMPTS: usize = 5;
/// How often a case is run (in a fresh container) when its journal was unreadable.
const RUN_ATTEMPTS: usize = 3;
/// What the container script prints when it gave up reading the journal.
const JOURNAL_UNREADABLE: &str = "@@journal-unreadable";

/// The shell script that runs `case` inside the container and prints what each checkpoint saw.
fn systemd_script(case: &Case) -> String {
    let units: Vec<String> = case.unit_names().into_iter().map(quote).collect();
    let units = units.join(" ");
    let mut s = String::from(
        r#"set -u
systemctl is-system-running --wait >/dev/null 2>&1
mkdir -p /run/rk
: > /run/rk/log
"#,
    );
    for (name, body) in &case.units {
        let body = body
            .replace("@LOG@", "/run/rk/log")
            .replace("@DIR@", "/run/rk");
        s.push_str(&format!(
            "cat > /run/systemd/system/{} <<'ROOKERY_UNIT_EOF'\n{body}ROOKERY_UNIT_EOF\n",
            quote(name)
        ));
    }
    s.push_str(&case.host.shell());
    s.push_str(&format!(
        r#"systemctl daemon-reload
cursor=
n=0
while [ -z "$cursor" ] && [ "$n" -lt {JOURNAL_ATTEMPTS} ]; do
  journalctl --sync
  cursor=$(journalctl -q -n1 -o cat --show-cursor 2>/dev/null | sed -n 's/^-- cursor: //p')
  n=$((n + 1))
  [ -n "$cursor" ] || sleep 0.2
done
lines=0
settle() {{
  i=0
  while [ -n "$(systemctl list-jobs --no-legend 2>/dev/null)" ] && [ "$i" -lt 600 ]; do
    sleep 0.05; i=$((i + 1))
  done
  sleep 0.3
}}
read_journal() {{
  n=0
  while :; do
    journalctl --sync
    if [ -n "$cursor" ]; then set -- --after-cursor="$cursor"; else set --; fi
    journalctl -q "$@" -o export --show-cursor \
      --output-fields=UNIT,JOB_TYPE,JOB_RESULT,JOB_ID > /run/rk/journal 2> /run/rk/journal.err && return 0
    n=$((n + 1))
    if [ "$n" -ge {JOURNAL_ATTEMPTS} ]; then
      echo "{JOURNAL_UNREADABLE} $(head -n1 /run/rk/journal.err)"
      exit 3
    fi
    sleep 0.2
  done
}}
checkpoint() {{
  read_journal
  c=$(sed -n 's/^-- cursor: //p' /run/rk/journal)
  [ -n "$c" ] && cursor=$c
  echo @@journal
  grep -v '^-- cursor: ' /run/rk/journal
  echo @@log
  tail -n +$((lines + 1)) /run/rk/log
  lines=$(wc -l < /run/rk/log)
  echo @@state
  systemctl show -p Id,ActiveState,SubState,Result,NRestarts {units}
  echo @@end
}}
"#,
        JOURNAL_ATTEMPTS = JOURNAL_ATTEMPTS,
        JOURNAL_UNREADABLE = JOURNAL_UNREADABLE,
    ));
    for cmd in &case.script {
        let line = match cmd {
            Cmd::Job(ty, unit, block) => format!(
                "timeout {} systemctl {}{ty} {} >/dev/null 2>&1\n",
                JOB_DEADLINE.as_secs(),
                if *block { "" } else { "--no-block " },
                quote(unit)
            ),
            Cmd::ResetFailed(unit) => format!("systemctl reset-failed {}\n", quote(unit)),
            Cmd::Settle => "settle\n".to_string(),
            Cmd::Sleep(d) => format!("sleep {}.{:03}\n", d.as_secs(), d.subsec_millis()),
            Cmd::Checkpoint => "checkpoint\n".to_string(),
        };
        s.push_str(&line);
    }
    s
}

/// `KEY=VALUE` records separated by blank lines (`journalctl -o export`, `systemctl show`).
fn records(text: &str) -> Vec<BTreeMap<String, String>> {
    let mut out = Vec::new();
    let mut cur = BTreeMap::new();
    for line in text.lines() {
        if line.is_empty() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else if let Some((k, v)) = line.split_once('=') {
            cur.insert(k.to_string(), v.to_string());
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// One `job` line per job of `units` the journal entries finished, skipping those in `done`.
///
/// systemd journals a job's result more than once: a failed job twice (the second time without
/// `JOB_ID`), and a restart job once
/// for its stop half (`JOB_TYPE=restart`, `Stopped …`) and once more for its start half, as
/// `JOB_TYPE=start`. The job's result is the last one under its `JOB_ID`, and its type `restart`
/// if any entry says so.
fn job_lines(
    units: &BTreeSet<&str>,
    entries: &[BTreeMap<String, String>],
    done: &mut BTreeSet<String>,
) -> Vec<String> {
    // By JOB_ID, in the order first seen: unit, type, last result.
    let mut jobs: Vec<(String, String, String, Option<String>)> = Vec::new();
    for rec in entries {
        let (Some(unit), Some(ty)) = (rec.get("UNIT"), rec.get("JOB_TYPE")) else {
            continue;
        };
        if !units.contains(unit.as_str()) {
            continue;
        }
        // The second entry of a failed job ("Job X/start failed with result ...") has no
        // `JOB_ID`, and says `start` for a restart's start half: it repeats the unit's last job.
        if rec.get("JOB_ID").is_none()
            && jobs
                .iter()
                .rev()
                .find(|j| &j.1 == unit)
                .is_some_and(|j| j.3.is_some() && j.3.as_ref() == rec.get("JOB_RESULT"))
        {
            continue;
        }
        let id = rec
            .get("JOB_ID")
            .or_else(|| rec.get("__CURSOR"))
            .cloned()
            .unwrap_or_default();
        let i = match jobs.iter().position(|j| j.0 == id) {
            Some(i) => i,
            None => {
                jobs.push((id, unit.clone(), ty.clone(), None));
                jobs.len() - 1
            }
        };
        if ty == "restart" {
            jobs[i].2 = ty.clone();
        }
        if let Some(result) = rec.get("JOB_RESULT") {
            jobs[i].3 = Some(result.clone());
        }
    }
    jobs.into_iter()
        .filter_map(|(id, unit, ty, result)| {
            let result = result?;
            done.insert(id).then(|| format!("job {unit} {ty} {result}"))
        })
        .collect()
}

/// Why one run of a case under systemd gave no usable trace.
#[derive(Debug, PartialEq, Eq)]
enum RunError {
    /// The journal could not be read even after retrying (e.g. "Failed to seek to cursor"): the
    /// trace would have been empty, which is not a divergence, so say so loudly.
    JournalUnreadable(String),
    Other(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::JournalUnreadable(why) => write!(
                f,
                "journal unreadable after {JOURNAL_ATTEMPTS} attempts in each of {RUN_ATTEMPTS} \
                 runs (not a divergence from systemd): {why}"
            ),
            RunError::Other(why) => f.write_str(why),
        }
    }
}

/// The reason the script gave up reading the journal, if it did.
fn journal_unreadable(out: &str) -> Option<&str> {
    out.lines()
        .find_map(|l| l.strip_prefix(JOURNAL_UNREADABLE))
        .map(str::trim)
}

/// Runs `run` until it succeeds, or fails with something other than an unreadable journal, or has
/// been tried `attempts` times (each a fresh container with a fresh journal).
fn run_with_retries<T>(
    attempts: usize,
    mut run: impl FnMut() -> Result<T, RunError>,
) -> Result<T, RunError> {
    let mut last = None;
    for _ in 0..attempts {
        match run() {
            Err(e @ RunError::JournalUnreadable(_)) => last = Some(e),
            done => return done,
        }
    }
    Err(last.unwrap_or_else(|| RunError::Other("no attempts".to_string())))
}

fn parse_systemd_output(case: &Case, out: &str) -> Trace {
    let units = case.unit_names();
    let mut trace = Vec::new();
    let mut seen_jobs = BTreeSet::new();
    let mut log = Vec::new();
    let mut seen = 0;
    let mut section = "";
    let (mut journal, mut logged, mut state) = (String::new(), Vec::new(), String::new());
    for line in out.lines() {
        match line {
            "@@journal" | "@@log" | "@@state" => section = line,
            "@@end" => {
                let mut lines = job_lines(
                    &units,
                    &records(&std::mem::take(&mut journal)),
                    &mut seen_jobs,
                );
                log.append(&mut logged);
                lines.extend(order_lines(&log, &mut seen));
                for rec in records(&std::mem::take(&mut state)) {
                    let get = |k: &str| rec.get(k).map(String::as_str).unwrap_or_default();
                    let mut l = format!(
                        "state {} {} {}",
                        get("Id"),
                        get("ActiveState"),
                        get("SubState")
                    );
                    if rec.contains_key("Result") {
                        l.push_str(&format!(" {} {}", get("Result"), get("NRestarts")));
                    }
                    lines.push(l);
                }
                trace.push(normalize(lines));
                section = "";
            }
            _ => match section {
                "@@journal" => {
                    journal.push_str(line);
                    journal.push('\n');
                }
                "@@log" => logged.push(line.to_string()),
                "@@state" => {
                    state.push_str(line);
                    state.push('\n');
                }
                _ => {}
            },
        }
    }
    trace
}

/// Stops and removes the container however the case ends.
struct Container(String);

impl Drop for Container {
    fn drop(&mut self) {
        let _ = podman(&["rm", "-f", "-t", "0", &self.0])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn run_systemd(case: &Case, image: &str) -> Result<Trace, String> {
    run_with_retries(RUN_ATTEMPTS, || run_systemd_once(case, image)).map_err(|e| e.to_string())
}

fn run_systemd_once(case: &Case, image: &str) -> Result<Trace, RunError> {
    let other = |s: String| RunError::Other(s);
    let name = format!("rookery-diff-{}-{}", std::process::id(), case.name);
    let started = podman(&["run", "-d", "--rm", "--name", &name, image])
        .stdout(Stdio::null())
        .status()
        .map_err(|e| other(format!("podman run: {e}")))?;
    if !started.success() {
        return Err(other(format!("podman run {image} failed: {started}")));
    }
    let _container = Container(name.clone());
    let mut child = podman(&["exec", "-i", &name, "sh", "-s"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| other(format!("podman exec: {e}")))?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(systemd_script(case).as_bytes())
        .map_err(|e| other(format!("writing the script: {e}")))?;
    let out = child
        .wait_with_output()
        .map_err(|e| other(format!("podman exec: {e}")))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if let Some(why) = journal_unreadable(&stdout) {
        return Err(RunError::JournalUnreadable(why.to_string()));
    }
    if !out.status.success() {
        return Err(other(format!(
            "the script failed in the container: {}",
            out.status
        )));
    }
    Ok(parse_systemd_output(case, &stdout))
}

// ---------------------------------------------------------------------------------------------
// The comparison

/// A difference rookery is allowed to have from systemd: in `case`'s checkpoint `checkpoint`,
/// `line` is only in systemd's trace (`missing`) or only in rookery's.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Allowed {
    case: String,
    checkpoint: usize,
    missing: bool,
    line: String,
}

fn load_allowed() -> Vec<Allowed> {
    let text = std::fs::read_to_string(cases_dir().join("allowed-differences")).unwrap();
    let mut out = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        if raw.trim().is_empty() || raw.starts_with('#') {
            continue;
        }
        let parsed = parse_allowed(raw);
        out.push(
            parsed.unwrap_or_else(|| panic!("allowed-differences:{}: bad entry: {raw}", i + 1)),
        );
    }
    out
}

/// `<case> <checkpoint> <-|+> <line> # <reason>`; the reason can't be empty.
fn parse_allowed(raw: &str) -> Option<Allowed> {
    let (entry, reason) = raw.split_once(" # ")?;
    if reason.trim().is_empty() {
        return None;
    }
    let mut words = entry.splitn(4, ' ');
    let case = words.next()?;
    let checkpoint = words.next()?.parse().ok()?;
    let missing = match words.next()? {
        "-" => true,
        "+" => false,
        _ => return None,
    };
    Some(Allowed {
        case: case.to_string(),
        checkpoint,
        missing,
        line: words.next()?.trim_end().to_string(),
    })
}

/// Every difference between the traces, as allowed-differences entries.
fn differences(case: &str, systemd: &Trace, rookery: &Trace) -> BTreeSet<Allowed> {
    let mut out = BTreeSet::new();
    for i in 0..systemd.len().max(rookery.len()) {
        let s: BTreeSet<&String> = systemd.get(i).into_iter().flatten().collect();
        let r: BTreeSet<&String> = rookery.get(i).into_iter().flatten().collect();
        for (lines, other, missing) in [(&s, &r, true), (&r, &s, false)] {
            for line in lines.difference(other) {
                out.insert(Allowed {
                    case: case.to_string(),
                    checkpoint: i + 1,
                    missing,
                    line: (*line).clone(),
                });
            }
        }
    }
    out
}

fn entry(a: &Allowed) -> String {
    format!(
        "{} {} {} {}",
        a.case,
        a.checkpoint,
        if a.missing { "-" } else { "+" },
        a.line
    )
}

#[test]
fn rookery_matches_systemd() {
    become_subreaper().unwrap();
    let cases = load_cases();
    let allowed = load_allowed();
    let names: BTreeSet<&str> = cases.iter().map(|c| c.name.as_str()).collect();
    let mut problems = Vec::new();
    for a in &allowed {
        if std::env::var("ROOKERY_DIFF_CASE").is_err() && !names.contains(a.case.as_str()) {
            problems.push(format!("allowed-differences names no case: {}", entry(a)));
        }
    }
    for case in &cases {
        let path = cases_dir().join(format!("{}.systemd", case.name));
        let Ok(recorded) = std::fs::read_to_string(&path) else {
            problems.push(format!(
                "{}: no recording of systemd ({}); record one with ROOKERY_DIFF_SYSTEMD=1 ROOKERY_DIFF_BLESS=1",
                case.name,
                path.display()
            ));
            continue;
        };
        let systemd = parse_trace(&recorded);
        let rookery = run_rookery(case);
        let found = differences(&case.name, &systemd, &rookery);
        let allowed_here: BTreeSet<Allowed> = allowed
            .iter()
            .filter(|a| a.case == case.name)
            .cloned()
            .collect();
        let unexpected: Vec<&Allowed> = found.difference(&allowed_here).collect();
        let stale: Vec<&Allowed> = allowed_here.difference(&found).collect();
        if !unexpected.is_empty() {
            problems.push(format!(
                "{}: rookery differs from systemd (- only systemd, + only rookery):\n  {}\nrookery's trace:\n{}",
                case.name,
                unexpected
                    .iter()
                    .map(|a| entry(a))
                    .collect::<Vec<_>>()
                    .join("\n  "),
                render(&rookery)
            ));
        }
        for a in stale {
            problems.push(format!(
                "{}: allowed difference no longer found, remove it: {}",
                case.name,
                entry(a)
            ));
        }
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n\n"));
}

#[test]
fn systemd_matches_recording() {
    if std::env::var("ROOKERY_DIFF_SYSTEMD").as_deref() != Ok("1") {
        eprintln!(
            "skipped: set ROOKERY_DIFF_SYSTEMD=1 to run the cases under real systemd in a container \
             (see tests/differential.rs)"
        );
        return;
    }
    let image = std::env::var("ROOKERY_DIFF_IMAGE").unwrap_or_else(|_| DEFAULT_IMAGE.to_string());
    let exists = podman(&["image", "exists", &image]).status();
    assert!(
        matches!(exists, Ok(s) if s.success()),
        "ROOKERY_DIFF_SYSTEMD=1 but {:?} can't find the image {image} ({exists:?}); build it with \
         `podman build -t {image} crates/rookery/tests/differential`",
        podman_command()
    );
    let bless = std::env::var("ROOKERY_DIFF_BLESS").as_deref() == Ok("1");
    let mut problems = Vec::new();
    for case in load_cases() {
        let trace = match run_systemd(&case, &image) {
            Ok(t) => t,
            Err(e) => {
                problems.push(format!("{}: {e}", case.name));
                continue;
            }
        };
        let path = cases_dir().join(format!("{}.systemd", case.name));
        if bless {
            std::fs::write(&path, render(&trace)).unwrap();
            eprintln!("recorded {}", path.display());
            continue;
        }
        let recorded = std::fs::read_to_string(&path).map(|t| parse_trace(&t));
        if recorded.as_ref().ok() != Some(&trace) {
            problems.push(format!(
                "{}: systemd's trace differs from the recording {}:\n{}",
                case.name,
                path.display(),
                render(&trace)
            ));
        }
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n\n"));
}

// ---------------------------------------------------------------------------------------------
// The retry logic (runs without a container)

#[test]
fn unreadable_journal_is_found_in_the_script_output() {
    let out = format!("@@journal\n@@end\n{JOURNAL_UNREADABLE} Failed to seek to cursor: Cannot assign requested address\n");
    assert_eq!(
        journal_unreadable(&out),
        Some("Failed to seek to cursor: Cannot assign requested address")
    );
    assert_eq!(
        journal_unreadable("@@journal\njob a.service start done\n@@end\n"),
        None
    );
    assert_eq!(
        journal_unreadable(&format!("{JOURNAL_UNREADABLE}\n")),
        Some("")
    );
}

#[test]
fn a_run_with_an_unreadable_journal_is_retried_until_it_reads() {
    let mut calls = 0;
    let got = run_with_retries(RUN_ATTEMPTS, || {
        calls += 1;
        if calls < RUN_ATTEMPTS {
            Err(RunError::JournalUnreadable("seek".to_string()))
        } else {
            Ok(calls)
        }
    });
    assert_eq!(got, Ok(RUN_ATTEMPTS));
    assert_eq!(calls, RUN_ATTEMPTS);
}

#[test]
fn a_journal_that_stays_unreadable_fails_loudly_after_the_bound() {
    let mut calls = 0;
    let got: Result<(), _> = run_with_retries(RUN_ATTEMPTS, || {
        calls += 1;
        Err(RunError::JournalUnreadable(format!("seek {calls}")))
    });
    assert_eq!(calls, RUN_ATTEMPTS);
    let err = got.unwrap_err();
    assert_eq!(
        err,
        RunError::JournalUnreadable(format!("seek {RUN_ATTEMPTS}"))
    );
    let text = err.to_string();
    assert!(text.contains("journal unreadable"), "{text}");
    assert!(text.contains("not a divergence"), "{text}");
}

#[test]
fn other_failures_and_successes_are_not_retried() {
    let mut calls = 0;
    let got: Result<(), _> = run_with_retries(RUN_ATTEMPTS, || {
        calls += 1;
        Err(RunError::Other("podman run failed".to_string()))
    });
    assert_eq!(
        (calls, got),
        (1, Err(RunError::Other("podman run failed".to_string())))
    );
    let mut calls = 0;
    assert_eq!(
        run_with_retries(RUN_ATTEMPTS, || {
            calls += 1;
            Ok::<_, RunError>(7)
        }),
        Ok(7)
    );
    assert_eq!(calls, 1);
}
