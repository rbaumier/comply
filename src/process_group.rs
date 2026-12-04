//! The process groups of the tools comply runs.
//!
//! A kill of its group reaches what a tool starts.
//! Ctrl-C reaches comply alone, so comply relays it.
//! No group outlives comply.

use std::io;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// The groups whose leader comply has not reaped.
static LIVE: Mutex<Vec<i32>> = Mutex::new(Vec::new());

/// The first signal comply caught, or 0.
static CAUGHT: AtomicI32 = AtomicI32::new(0);

/// How long a signalled tool has to stop.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// The longest pause between two exit checks.
const MAX_PAUSE: Duration = Duration::from_millis(50);

/// The live groups, even after a panic held the lock.
fn live() -> MutexGuard<'static, Vec<i32>> {
    LIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The group `child` heads.
/// `None` for an id no group can have.
fn group_of(child: &Child) -> Option<i32> {
    i32::try_from(child.id()).ok().filter(|group| *group > 0)
}

/// Spawns `cmd` at the head of a new process group.
/// The group is listed before a signal can miss it.
/// A signal already caught ends comply instead.
pub(crate) fn spawn(cmd: &mut Command) -> io::Result<Child> {
    watch_signals();
    honour_signal();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    let mut groups = live();
    let child = cmd.spawn()?;
    groups.extend(group_of(&child));
    Ok(child)
}

/// Whether `child` exited within `timeout`, left unreaped.
/// A caught signal cuts the wait to `STOP_GRACE`.
pub(crate) fn wait_exit(child: &mut Child, timeout: Duration) -> io::Result<bool> {
    let started = Instant::now();
    let mut limit = timeout;
    let mut pause = Duration::from_millis(1);
    loop {
        if has_exited(child)? {
            return Ok(true);
        }
        if CAUGHT.load(Ordering::SeqCst) != 0 {
            limit = limit.min(started.elapsed().saturating_add(STOP_GRACE));
        }
        if started.elapsed() >= limit {
            return Ok(false);
        }
        std::thread::sleep(pause);
        pause = pause.saturating_mul(2).min(MAX_PAUSE);
    }
}

/// Kills the group `child` heads.
/// Its unreaped leader keeps the group id its own.
pub(crate) fn kill(child: &Child) {
    if let Some(group) = group_of(child) {
        send(group, Signal::Kill);
    }
}

/// Unlists the group of `child`, then reaps its leader.
/// Unlisted first: no signal reaches a reaped group.
/// A caught signal ends comply before that.
pub(crate) fn reap(child: &mut Child) -> io::Result<ExitStatus> {
    honour_signal();
    if let Some(group) = group_of(child) {
        live().retain(|listed| *listed != group);
    }
    child.wait()
}

/// Ends comply if it caught a signal.
/// Every listed group is killed first.
fn honour_signal() {
    let signal = CAUGHT.load(Ordering::SeqCst);
    if signal != 0 {
        stop(&live(), signal);
    }
}

/// A signal comply sends to a group.
enum Signal {
    /// The one it caught.
    Relayed(i32),
    /// The kill no process can catch.
    Kill,
}

/// Starts, once, the thread that relays SIGINT and SIGTERM.
/// A signal ignored at start stays ignored.
#[cfg(unix)]
fn watch_signals() {
    static WATCHING: std::sync::Once = std::sync::Once::new();
    WATCHING.call_once(|| {
        let caught: Vec<i32> = [libc::SIGINT, libc::SIGTERM]
            .into_iter()
            .filter(|signal| !is_ignored(*signal))
            .collect();
        let Ok(mut signals) = signal_hook::iterator::Signals::new(&caught) else {
            return;
        };
        std::thread::spawn(move || {
            for signal in signals.forever() {
                relay(signal);
            }
        });
    });
}

/// Relays a first `signal` to every listed group.
/// Without any, or on a second signal, comply ends.
#[cfg(unix)]
fn relay(signal: i32) {
    let groups = live();
    if groups.is_empty() || CAUGHT.swap(signal, Ordering::SeqCst) != 0 {
        stop(&groups, signal);
    }
    for group in groups.iter() {
        send(*group, Signal::Relayed(signal));
    }
}

/// Kills every group in `groups`, then ends comply by `signal`.
/// The caller holds the list, so no group joins it.
#[cfg(unix)]
fn stop(groups: &[i32], signal: i32) -> ! {
    for group in groups {
        send(*group, Signal::Kill);
    }
    signal_hook::low_level::emulate_default_handler(signal).ok();
    // SAFETY: `_exit` only ends the process.
    // It runs only if the default action did not.
    unsafe { libc::_exit(128_i32.saturating_add(signal)) }
}

/// Sends `signal` to every process of `group`.
#[cfg(unix)]
fn send(group: i32, signal: Signal) {
    let number = match signal {
        Signal::Relayed(number) => number,
        Signal::Kill => libc::SIGKILL,
    };
    // SAFETY: `kill` reads two integers and touches no memory.
    unsafe { libc::kill(group.saturating_neg(), number) };
}

/// Whether `signal` was ignored when comply started.
#[cfg(unix)]
fn is_ignored(signal: i32) -> bool {
    // SAFETY: a zeroed `sigaction` is a valid out-parameter.
    let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: a null new action only reads the current one.
    let read = unsafe { libc::sigaction(signal, std::ptr::null(), &raw mut current) };
    read == 0 && current.sa_sigaction == libc::SIG_IGN
}

/// Whether `child` exited, left unreaped.
/// Its id, and so its group id, stays reserved.
#[cfg(unix)]
fn has_exited(child: &mut Child) -> io::Result<bool> {
    // SAFETY: a zeroed `siginfo_t` is a valid out-parameter.
    let mut exit: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let flags = libc::WEXITED | libc::WNOWAIT | libc::WNOHANG;
    // SAFETY: `exit` outlives the call; WNOWAIT reaps nothing.
    let waited = unsafe { libc::waitid(libc::P_PID, child.id(), &raw mut exit, flags) };
    if waited != 0 {
        let error = io::Error::last_os_error();
        let is_retry = error.kind() == io::ErrorKind::Interrupted;
        return if is_retry { Ok(false) } else { Err(error) };
    }
    // SAFETY: `waitid` filled `exit`, or left it zeroed.
    Ok(unsafe { exit.si_pid() } != 0)
}

/// No signal is relayed off Unix.
#[cfg(not(unix))]
fn watch_signals() {}

/// No signal is caught off Unix.
#[cfg(not(unix))]
fn stop(_groups: &[i32], _signal: i32) {}

/// No process group exists off Unix.
#[cfg(not(unix))]
fn send(_group: i32, _signal: Signal) {}

/// Off Unix, a handle keeps the process id reserved.
#[cfg(not(unix))]
fn has_exited(child: &mut Child) -> io::Result<bool> {
    child.try_wait().map(|status| status.is_some())
}
