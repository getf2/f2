//! What's slowing the Mac, for Quick Open: "what's slowing my mac", "why
//! is my mac slow", "cpu usage", "task manager". How busy it is (the
//! processor, the memory), and the apps using the most of either, each to
//! quit. Measured over a little over half a second, as Activity Monitor
//! measures it, with what an app has working for it counted as its own (a
//! browser's tabs, an editor's helpers: macOS says whose they are).

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub fn asked(q: &str) -> bool {
    let lower = q.trim().trim_end_matches(['?', '!', '.']).to_lowercase().replace('’', "'");
    const ASKED: &[&str] = &[
        "what's slowing my mac",
        "whats slowing my mac",
        "what is slowing my mac",
        "what's slowing down my mac",
        "what's slowing my mac down",
        "why is my mac slow",
        "why is my mac so slow",
        "my mac is slow",
        "mac is slow",
        "mac slow",
        "slow mac",
        "cpu",
        "cpu usage",
        "memory usage",
        "ram usage",
        "what's using my cpu",
        "what's using the cpu",
        "what's using cpu",
        "what's using memory",
        "what's using my memory",
        "what's using ram",
        "memory hogs",
        "cpu hogs",
        "task manager",
        "processes",
        "is my mac busy",
        "why is my fan loud",
        "why is my fan on",
        "why is my mac hot",
        "why is my mac so hot",
    ];
    ASKED.contains(&lower.as_str())
}

/// An app's share: its name, where it is, its process (to quit it), the
/// processor (percent of one core, as Activity Monitor says it) and its
/// memory (bytes, its footprint).
#[derive(Clone, Debug)]
pub struct Use {
    pub name: String,
    pub path: PathBuf,
    pub pid: i32,
    pub cpu: f64,
    pub memory: u64,
}

/// How busy the Mac is: the processor (percent of all of it), memory used
/// and all there is (bytes), the memory's pressure (0 fine, 1 tight, 2
/// critical), and the apps, busiest first.
#[derive(Clone, Debug)]
pub struct Busy {
    pub cpu: f64,
    pub used: u64,
    pub total: u64,
    pub pressure: u8,
    pub apps: Vec<Use>,
}

unsafe extern "C" {
    /// The process responsible for `pid`: the app a helper or a tab works
    /// for (as Activity Monitor groups them). libquarantine's, in libSystem.
    fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
}

/// Each process's processor time so far (mach ticks) and memory.
pub type Processes = HashMap<i32, (u64, u64)>;

/// The processes there are, of those that are the user's (others' can't
/// be looked at, nor quit).
pub fn processes() -> Processes {
    let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if n <= 0 {
        return HashMap::new();
    }
    let mut pids = vec![0i32; n as usize + 64];
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), (pids.len() * size_of::<i32>()) as i32) };
    pids.truncate(n.max(0) as usize);
    pids.into_iter()
        .filter(|pid| *pid > 0)
        .filter_map(|pid| {
            let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
            let got = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, (&raw mut info).cast()) };
            (got == 0).then_some((pid, (info.ri_user_time + info.ri_system_time, info.ri_phys_footprint)))
        })
        .collect()
}

/// This Mac's host port, asked for once: each asking's another reference
/// to it, and the monitor (src/monitor.rs) asks all day.
fn host() -> libc::mach_port_t {
    static HOST: std::sync::OnceLock<libc::mach_port_t> = std::sync::OnceLock::new();
    #[allow(deprecated)]
    *HOST.get_or_init(|| unsafe { libc::mach_host_self() })
}

/// A core's ticks since the Mac started: apps', the system's, idle, and
/// low-priority apps' (they go round past u32's end).
pub type Ticks = [u32; 4];

/// Each core's ticks.
pub fn cores() -> Vec<Ticks> {
    let (mut cores, mut info, mut count) = (0, std::ptr::null_mut(), 0);
    let got = unsafe { libc::host_processor_info(host(), libc::PROCESSOR_CPU_LOAD_INFO, &mut cores, &mut info, &mut count) };
    if got != 0 || info.is_null() {
        return Vec::new();
    }
    let ticks = unsafe { std::slice::from_raw_parts(info.cast::<u32>(), count as usize) }.chunks_exact(4).map(|c| [c[0], c[1], c[2], c[3]]).collect();
    #[allow(deprecated)]
    unsafe {
        libc::vm_deallocate(libc::mach_task_self(), info as usize, count as usize * size_of::<libc::integer_t>())
    };
    ticks
}

/// What each core did between two looks: apps' share of its time, and the
/// system's (0 to 1).
pub fn shares(before: &[Ticks], after: &[Ticks]) -> Vec<(f64, f64)> {
    before
        .iter()
        .zip(after)
        .map(|(b, a)| {
            let [user, system, idle, nice] = [0, 1, 2, 3].map(|i| f64::from(a[i].wrapping_sub(b[i])));
            let all = user + system + idle + nice;
            if all > 0. { ((user + nice) / all, system / all) } else { (0., 0.) }
        })
        .collect()
}

/// All the cores together: apps' share, and the system's.
pub fn whole(shares: &[(f64, f64)]) -> (f64, f64) {
    let n = shares.len().max(1) as f64;
    (shares.iter().map(|s| s.0).sum::<f64>() / n, shares.iter().map(|s| s.1).sum::<f64>() / n)
}

/// The memory, as Activity Monitor counts it, in bytes: apps', what can't
/// be moved (wired), compressed, and all there is.
#[derive(Clone, Copy, Debug, Default)]
pub struct Memory {
    pub apps: u64,
    pub wired: u64,
    pub compressed: u64,
    pub total: u64,
}

impl Memory {
    pub fn used(&self) -> u64 {
        (self.apps + self.wired + self.compressed).min(self.total)
    }
}

/// One of the system's numbers, by name ("hw.memsize"), as it keeps it.
pub fn sysctl<T: Copy>(name: &std::ffi::CStr) -> Option<T> {
    let mut value = std::mem::MaybeUninit::<T>::zeroed();
    let mut size = size_of::<T>();
    let got = unsafe { libc::sysctlbyname(name.as_ptr(), value.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) };
    // (Whole: T's any bytes at all, a number or a struct of them.)
    (got == 0 && size == size_of::<T>()).then(|| unsafe { value.assume_init() })
}

pub fn memory() -> Memory {
    let total = sysctl::<u64>(c"hw.memsize").unwrap_or(0);
    let mut vm: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = (size_of::<libc::vm_statistics64>() / size_of::<libc::integer_t>()) as libc::mach_msg_type_number_t;
    if unsafe { libc::host_statistics64(host(), libc::HOST_VM_INFO64, (&raw mut vm).cast(), &mut count) } != 0 {
        return Memory { total, ..Default::default() };
    }
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
    let bytes = |pages: u32| u64::from(pages) * page;
    Memory { apps: bytes(vm.internal_page_count.saturating_sub(vm.purgeable_count)), wired: bytes(vm.wire_count), compressed: bytes(vm.compressor_page_count), total }
}

/// The memory's pressure, as macOS sees it (0 fine, 1 tight, 2 critical).
pub fn pressure() -> u8 {
    match sysctl::<i32>(c"kern.memorystatus_vm_pressure_level") {
        Some(4) => 2,
        Some(2) => 1,
        _ => 0,
    }
}

/// Mach ticks' nanoseconds: how many a tick is, as a fraction.
#[allow(deprecated)]
fn timebase() -> (f64, f64) {
    let mut base = libc::mach_timebase_info { numer: 1, denom: 1 };
    unsafe { libc::mach_timebase_info(&mut base) };
    (f64::from(base.numer), f64::from(base.denom.max(1)))
}

/// The apps running (but F2), by process: each one's name, and where it is.
pub type Running = HashMap<i32, (String, PathBuf)>;

pub fn running() -> Running {
    crate::macos::running_apps().into_iter().map(|(pid, name, path)| (pid, (name, path))).collect()
}

/// What each of `apps` used between two looks, `elapsed` apart, with what
/// it has working for it; busiest first.
pub fn uses(apps: &Running, before: &Processes, after: &Processes, elapsed: Duration) -> Vec<Use> {
    let (numer, denom) = timebase();
    let ns = |ticks: u64| ticks as f64 * numer / denom;
    let elapsed = (elapsed.as_nanos() as f64).max(1.);
    let mut shares: HashMap<i32, (f64, u64)> = HashMap::new();
    for (pid, (ticks, footprint)) in after {
        let owner = match unsafe { responsibility_get_pid_responsible_for_pid(*pid) } {
            owner if owner > 0 => owner,
            _ => *pid,
        };
        if !apps.contains_key(&owner) {
            continue;
        }
        // (One that's just started: its memory, not yet its time.)
        let ran = before.get(pid).map_or(0, |(was, _)| ticks.saturating_sub(*was));
        let share = shares.entry(owner).or_default();
        share.0 += ns(ran) / elapsed * 100.;
        share.1 += footprint;
    }
    let mut uses: Vec<Use> = shares
        .into_iter()
        .filter_map(|(pid, (cpu, memory))| {
            let (name, path) = apps.get(&pid)?.clone();
            Some(Use { name, path, pid, cpu, memory })
        })
        .collect();
    uses.sort_by(|a, b| b.cpu.total_cmp(&a.cpu).then(b.memory.cmp(&a.memory)));
    uses
}

/// Measure it. (Takes a little over half a second: not on the main thread.)
pub fn measure() -> Busy {
    let apps = running();
    let (before, cores_before, started) = (processes(), cores(), Instant::now());
    std::thread::sleep(Duration::from_millis(600));
    let (after, cores_after, elapsed) = (processes(), cores(), started.elapsed());
    let (user, system) = whole(&shares(&cores_before, &cores_after));
    let memory = memory();
    Busy { cpu: (user + system) * 100., used: memory.used(), total: memory.total, pressure: pressure(), apps: uses(&apps, &before, &after, elapsed) }
}

/// Those to show: the busiest (using the processor at all), then those
/// using the most memory, five at most.
pub fn heaviest(busy: &Busy) -> Vec<Use> {
    let mut shown: Vec<Use> = busy.apps.iter().filter(|a| a.cpu >= 1.).take(3).cloned().collect();
    let mut by_memory: Vec<&Use> = busy.apps.iter().collect();
    by_memory.sort_by_key(|a| std::cmp::Reverse(a.memory));
    for app in by_memory {
        if shown.len() >= 5 {
            break;
        }
        if !shown.iter().any(|s| s.pid == app.pid) {
            shown.push(app.clone());
        }
    }
    shown
}

/// How busy, in a word, and what to do: "Not busy", "Busy", "Very busy";
/// and how bad (0 to 2).
pub fn verdict(busy: &Busy) -> (&'static str, &'static str, u8) {
    let memory = busy.used as f64 / busy.total.max(1) as f64;
    match (busy.cpu, busy.pressure) {
        (_, 2) => ("Out of memory", "Quit an app or two you're not using", 2),
        (c, _) if c >= 80. => ("Very busy", "Something's working hard: quit what you don't need", 2),
        (_, 1) => ("Memory's tight", "Quitting an app you're not using frees some", 1),
        (c, _) if c >= 40. => ("Busy", "It's working on something", 1),
        _ if memory >= 0.9 => ("Not busy", "The memory's nearly all used, but macOS makes room as it needs", 0),
        _ => ("Not busy", "Nothing's slowing it down", 0),
    }
}

#[cfg(test)]
mod tests {
    use super::{asked, cores, measure, shares, whole};

    #[test]
    fn asking() {
        assert!(asked("What's slowing my Mac?"));
        assert!(asked("task manager"));
        assert!(asked("why is my fan loud"));
        assert!(!asked("cpu-z"));
        assert!(!asked("activity monitor"), "the app");
    }

    #[test]
    fn measuring() {
        let busy = measure();
        assert!(busy.total > 0 && busy.used > 0 && busy.used <= busy.total);
        assert!((0. ..=100.).contains(&busy.cpu));
    }

    #[test]
    fn each_core() {
        assert_eq!(cores().len(), std::thread::available_parallelism().unwrap().get());
        // A quarter apps', a quarter the system's; one idle; and one whose
        // count went round past its end.
        let before = [[100, 100, 100, 100], [0, 0, 5, 0], [u32::MAX - 9, 0, 0, 0]];
        let after = [[120, 125, 150, 105], [0, 0, 55, 0], [40, 0, 50, 0]];
        let each = shares(&before, &after);
        assert_eq!(each, [(0.25, 0.25), (0., 0.), (0.5, 0.)]);
        assert_eq!(whole(&each), (0.25, 0.25 / 3.));
        assert_eq!(shares(&before, &before)[0], (0., 0.), "no time gone by");
    }
}
