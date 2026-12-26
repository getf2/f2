//! How the Mac's doing, in the menu bar, as iStat Menus does it (drawn by
//! src/macos/monitor.m): the processor, the memory's pressure, graphics
//! and the network beside the clock; clicked, the last few minutes of
//! each, every core, the disk, and the apps using the most, to quit. In
//! beta, and off unless Settings › System Monitor turns it on.
//!
//! Kept light: one thread, out of everything else's way, looks every
//! couple of seconds (a few calls to the kernel) and not at all while the
//! screen's asleep. Apps are only looked at while the menu's open.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui::App;

use crate::busy;
use crate::macos::{self, MonitorLook, MonitorSample};
use crate::settings::{Monitor, Settings};

pub const COLOR: u32 = 0x30b0c7;

/// As monitor.m has them: the menu opened, or closed; an app to quit (its
/// process); Settings; the screen asleep, or awake.
const OPENED: i32 = 1;
const CLOSED: i32 = 2;
const QUIT: i32 = 3;
const SETTINGS: i32 = 4;
const ASLEEP: i32 = 5;
const AWAKE: i32 = 6;

/// Apps sent to the menu: these many of those using the processor most, and
/// of those using the most memory (it shows either).
const MOST: usize = 6;
/// Between looks at the apps' processor time, as the menu opens.
const FIRST_LOOK: Duration = Duration::from_millis(600);
/// The disk's free space, looked at this often while the menu's open.
const DISK: Duration = Duration::from_secs(30);

struct Watching {
    /// Which watch it is: one that's not the last ends.
    turn: u64,
    on: bool,
    open: bool,
    asleep: bool,
    every: Duration,
}

static WATCHING: Mutex<Watching> = Mutex::new(Watching { turn: 0, on: false, open: false, asleep: false, every: Duration::from_secs(2) });
static CHANGED: Condvar = Condvar::new();
static AVAILABLE: AtomicBool = AtomicBool::new(false);
/// Settings' monitor, as it was last put up (None: it's off).
static APPLIED: Mutex<Option<Monitor>> = Mutex::new(None);
static CHOSEN: OnceLock<UnboundedSender<(i32, i64)>> = OnceLock::new();

/// Whether it's there to have: beta features are on.
pub fn available() -> bool {
    AVAILABLE.load(Ordering::Relaxed)
}

pub fn init(cx: &mut App) {
    let (tx, mut rx) = unbounded();
    let _ = CHOSEN.set(tx);
    cx.spawn(async move |cx| {
        while let Some((what, id)) = rx.next().await {
            cx.update(|cx| match what {
                QUIT => _ = macos::quit_app(id as i32, false),
                SETTINGS => {
                    crate::settings_window::open_at("monitor", cx);
                    cx.activate(true);
                }
                _ => {}
            });
        }
    })
    .detach();
    apply(cx);
    cx.observe_global::<Settings>(apply).detach();
}

fn apply(cx: &mut App) {
    let settings = Settings::get(cx);
    AVAILABLE.store(settings.beta, Ordering::Relaxed);
    let wanted = (settings.beta && settings.monitor.on).then(|| settings.monitor.clone());
    {
        let mut applied = APPLIED.lock().unwrap();
        if *applied == wanted {
            return;
        }
        *applied = wanted.clone();
    }
    macos::monitor_setup(wanted.as_ref().map(look), told);
    let mut watching = WATCHING.lock().unwrap();
    let was = std::mem::replace(&mut watching.on, wanted.is_some());
    if let Some(wanted) = wanted {
        watching.every = Duration::from_secs(u64::from(wanted.every.clamp(1, 60)));
        if !was {
            watching.turn += 1;
            watching.open = false;
            let turn = watching.turn;
            std::thread::Builder::new().name("monitor".into()).spawn(move || watch(turn)).ok();
        }
    }
    drop(watching);
    CHANGED.notify_all();
}

fn look(m: &Monitor) -> MonitorLook {
    use crate::settings::MonitorStyle::*;
    MonitorLook {
        processor: m.processor,
        memory: m.memory,
        graphics: m.graphics,
        network: m.network,
        graphs: matches!(m.style, Graphs | Both),
        numbers: matches!(m.style, Numbers | Both),
        used: m.memory_used,
    }
}

/// Its menu, opened (from Quick Open); off, its settings, to turn it on.
pub fn open(cx: &mut App) {
    if APPLIED.lock().unwrap().is_some() {
        macos::monitor_open();
    } else {
        crate::settings_window::open_at("monitor", cx);
        cx.activate(true);
    }
}

extern "C" fn told(what: i32, id: i64) {
    match what {
        OPENED | CLOSED | ASLEEP | AWAKE => {
            let mut watching = WATCHING.lock().unwrap();
            match what {
                OPENED | CLOSED => watching.open = what == OPENED,
                _ => watching.asleep = what == ASLEEP,
            }
            drop(watching);
            CHANGED.notify_all();
        }
        _ => {
            if let Some(tx) = CHOSEN.get() {
                let _ = tx.unbounded_send((what, id));
            }
        }
    }
}

/// Bytes in and out so far, over the Mac's own connections (Wi-Fi,
/// Ethernet, a phone's: "en"). A VPN's go through one of them, so they're
/// not counted again; nor what the Mac says to itself.
fn network() -> (u64, u64) {
    let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_IFLIST2, 0];
    let mut len = 0;
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 6, std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) } != 0 {
        return (0, 0);
    }
    // (Room for one that's just come up.)
    let mut buffer = vec![0u8; len + 1024];
    len = buffer.len();
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 6, buffer.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) } != 0 {
        return (0, 0);
    }
    buffer.truncate(len);
    let (mut down, mut up, mut at) = (0u64, 0u64, 0);
    // Each message starts with its length (u16), its version, and its kind.
    while at + 4 <= buffer.len() {
        let size = u16::from_ne_bytes([buffer[at], buffer[at + 1]]) as usize;
        if size < 4 || at + size > buffer.len() {
            break;
        }
        if i32::from(buffer[at + 3]) == libc::RTM_IFINFO2 && size >= size_of::<libc::if_msghdr2>() {
            let message: libc::if_msghdr2 = unsafe { std::ptr::read_unaligned(buffer[at..].as_ptr().cast()) };
            let mut name = [0; libc::IF_NAMESIZE];
            let named = unsafe { libc::if_indextoname(message.ifm_index.into(), name.as_mut_ptr()) };
            if !named.is_null() && unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }.to_bytes().starts_with(b"en") {
                let data = message.ifm_data;
                down += data.ifi_ibytes;
                up += data.ifi_obytes;
            }
        }
        at += size;
    }
    (down, up)
}

/// What's counted from when the Mac started, to take the next look from.
struct Counts {
    at: Instant,
    cores: Vec<busy::Ticks>,
    network: (u64, u64),
}

impl Counts {
    fn now() -> Counts {
        Counts { at: Instant::now(), cores: busy::cores(), network: network() }
    }
}

/// How the Mac's doing: since `before`, for what's counted.
fn sample(before: &Counts, now: &Counts) -> MonitorSample {
    let shares = busy::shares(&before.cores, &now.cores);
    let (user, system) = busy::whole(&shares);
    let memory = busy::memory();
    let secs = now.at.duration_since(before.at).as_secs_f64().max(0.001);
    // (A connection gone takes its count with it: nothing, not less.)
    let rate = |now: u64, before: u64| now.saturating_sub(before) as f64 / secs;
    let mut cores = [0f32; macos::MONITOR_CORES];
    for (core, (user, system)) in cores.iter_mut().zip(&shares) {
        *core = (user + system) as f32;
    }
    MonitorSample {
        user,
        system,
        core_count: shares.len().min(cores.len()) as i32,
        cores,
        memory_apps: memory.apps as f64,
        memory_wired: memory.wired as f64,
        memory_compressed: memory.compressed as f64,
        memory_total: memory.total as f64,
        swap: busy::sysctl::<libc::xsw_usage>(c"vm.swapusage").map_or(0., |s| s.xsu_used as f64),
        // (What `memory_pressure` says is free, the other way round.)
        pressure: busy::sysctl::<u32>(c"kern.memorystatus_level").map_or(0., |free| 1. - f64::from(free.min(100)) / 100.),
        pressure_level: busy::pressure().into(),
        graphics: macos::graphics_use().unwrap_or(-1.),
        down: rate(now.network.0, before.network.0),
        up: rate(now.network.1, before.network.1),
    }
}

/// The apps to show: those using the processor most, then those using the
/// most memory that aren't among them.
fn most(uses: Vec<busy::Use>) -> Vec<busy::Use> {
    let mut by_memory: Vec<usize> = (0..uses.len()).collect();
    by_memory.sort_by_key(|i| std::cmp::Reverse(uses[*i].memory));
    by_memory.truncate(MOST);
    uses.into_iter().enumerate().filter(|(i, _)| *i < MOST || by_memory.contains(i)).map(|(_, u)| u).collect()
}

/// The apps, and F2 (a monitor that left itself out wouldn't be honest).
fn apps() -> busy::Running {
    let mut apps = busy::running();
    if let Ok(exe) = std::env::current_exe() {
        let bundle = exe.ancestors().find(|p| p.extension().is_some_and(|x| x == "app")).unwrap_or(&exe);
        apps.insert(std::process::id() as i32, (crate::APP_NAME.into(), bundle.to_path_buf()));
    }
    apps
}

/// Look, tell the menu bar, and wait: till it's turned off (or on again:
/// then it's another's turn).
fn watch(turn: u64) {
    // (The system may put it off a little, to do with other small things.)
    unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0) };
    let mut before = Counts::now();
    // (The first soon: there's nothing to show till it's looked twice.)
    let mut next = before.at + FIRST_LOOK;
    let mut open = false;
    // While the menu's open: the processes as they were, when to look
    // again, and when the disk was looked at.
    let mut processes: Option<(Instant, busy::Processes)> = None;
    let mut next_apps = next;
    let mut disk: Option<Instant> = None;
    loop {
        let every = {
            let watching = WATCHING.lock().unwrap();
            let due = if open { next.min(next_apps) } else { next };
            let still = |w: &mut Watching| w.on && w.turn == turn && !w.asleep && w.open == open;
            let (mut watching, _) = CHANGED.wait_timeout_while(watching, due.saturating_duration_since(Instant::now()), still).unwrap();
            let slept = watching.asleep;
            while watching.asleep && watching.on && watching.turn == turn {
                watching = CHANGED.wait(watching).unwrap();
            }
            if !watching.on || watching.turn != turn {
                return;
            }
            open = watching.open;
            let every = watching.every;
            drop(watching);
            if slept {
                (before, processes) = (Counts::now(), None);
                next = before.at + FIRST_LOOK;
            }
            every
        };
        if Instant::now() >= next {
            let now = Counts::now();
            macos::monitor_sample(&sample(&before, &now));
            before = now;
            next = before.at + every;
        }
        if !open {
            (processes, disk) = (None, None);
            continue;
        }
        if disk.is_none_or(|at| at.elapsed() >= DISK) {
            disk = Some(Instant::now());
            if let Some((free, size)) = crate::this_mac::storage() {
                macos::monitor_disk(free, size);
            }
        }
        match &processes {
            Some(_) if Instant::now() < next_apps => {}
            Some((was, earlier)) => {
                let (at, now) = (Instant::now(), busy::processes());
                macos::monitor_apps(&most(busy::uses(&apps(), earlier, &now, at - *was)));
                processes = Some((at, now));
                // (With the rest, from here on.)
                next_apps = if next > at + FIRST_LOOK / 2 { next } else { next + every };
            }
            None => {
                let at = Instant::now();
                processes = Some((at, busy::processes()));
                next_apps = at + FIRST_LOOK;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks() {
        let before = Counts::now();
        std::thread::sleep(Duration::from_millis(200));
        let s = sample(&before, &Counts::now());
        println!("{s:?}");
        assert!((0. ..=1.).contains(&(s.user + s.system)) && s.core_count > 0);
        assert!(s.cores[..s.core_count as usize].iter().all(|c| (0. ..=1.).contains(c)));
        assert!(s.memory_total > 0. && s.memory_apps > 0. && s.memory_wired > 0.);
        assert!((0. ..=1.).contains(&s.pressure) && (0..=2).contains(&s.pressure_level));
        assert!(s.graphics <= 1. && s.down >= 0. && s.up >= 0.);
    }

    #[test]
    fn counted_since() {
        let at = Instant::now();
        let counts = |secs, network| Counts { at: at + Duration::from_secs(secs), cores: vec![], network };
        let s = sample(&counts(0, (1_000, 500)), &counts(2, (21_000, 4_500)));
        assert_eq!((s.down, s.up), (10_000., 2_000.));
        let gone = sample(&counts(0, (1_000, 500)), &counts(2, (0, 0)));
        assert_eq!((gone.down, gone.up), (0., 0.), "a connection gone");
    }

    #[test]
    fn those_using_most() {
        let app = |pid: i32, cpu: f64, memory: u64| busy::Use { name: pid.to_string(), path: Default::default(), pid, cpu, memory };
        // Busiest first, as `uses` has them: the last two use the memory.
        let uses: Vec<_> = (0..20).map(|i| app(i, 20. - f64::from(i), if i >= 18 { 900 } else { 100 - i as u64 })).collect();
        let shown: Vec<i32> = most(uses).iter().map(|a| a.pid).collect();
        assert_eq!(shown, [0, 1, 2, 3, 4, 5, 18, 19]);
    }
}
