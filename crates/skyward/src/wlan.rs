//! The phone's WLAN inside the recovery, on a thread of its own: the driver
//! brought up, the phone's own wpa_supplicant joining networks, and an
//! address asked for over DHCP and kept. The screen is told how things
//! stand each time that changes.

use anyhow::{bail, ensure, Context, Result};
use skyward_config::Wlan as Config;
use skyward_net::dhcp::{self, Kept, Lease};
use skyward_net::http::Servers;
use skyward_net::iface;
use skyward_net::reach::{self, Reach};
use skyward_net::supplicant::{self, Bss, Control, Event as Told, Security};
use skyward_net::wlan::{self, Joined, Link, Next, Power, Stage, Traffic, Wlan};
use skyward_sys::worker::{self, Teller};
use std::fs;
use std::net::Ipv4Addr;
use std::os::fd::RawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// The supplicant's settings, and the folder of its control socket, in the
/// recovery service's own folder.
const HOME: &str = "/skyward/run/supplicant";

/// The user the supplicant takes on as it starts, who has to be able to
/// make its socket.
const WIFI: u32 = 1010;

const ASSETS: &str = "/skyward/run/wlan-assets";
// A startup using the installed vendor must finish before it is detached.
static ASSET_LOCK: Mutex<()> = Mutex::new(());

/// How long the driver may take to make its interface, the chip's firmware
/// loading meanwhile.
const INTERFACE_WAIT: Duration = Duration::from_secs(20);

/// How long the supplicant may take to open its control socket.
const SOCKET_WAIT: Duration = Duration::from_secs(10);

/// How long the supplicant gets to end once asked to.
const END_WAIT: Duration = Duration::from_secs(3);

/// How often a network joined is read for its signal.
const POLL: Duration = Duration::from_secs(5);

/// How often what went over the interface is counted, for how fast it
/// goes.
const TRAFFIC: Duration = Duration::from_secs(1);

/// How long after the network gave no address it is asked again.
const RETRY: Duration = Duration::from_secs(10);

/// What the screen asks of the WLAN.
pub enum Command {
    On,
    Off,
    Scan,
    Join { ssid: Vec<u8>, name: String, security: Security, password: String },
    Leave,
}

/// What comes to the thread: a command, how asking for an address went,
/// how far the network joined reaches, or that the screen has let the
/// thread go.
enum Inbox {
    Command(Command),
    Address(u64, Result<Asked>),
    Reach(u64, Reach),
    End,
}

enum Asked {
    Got(Lease),
    Kept(Kept),
}

/// What the thread tells the screen: how the WLAN stands, or how fast data
/// went over it in the last second.
enum Report {
    Wlan(Wlan),
    Traffic(Traffic),
}

pub struct Worker {
    /// What the thread is asked, each of which wakes it.
    inbox: Teller<Inbox>,
    /// What the screen is told. The thread is waited for once it has been
    /// asked to end.
    worker: worker::Worker<Report>,
}

impl Worker {
    /// Start the thread, with the WLAN off. `modules` are the folders the
    /// driver's modules are found in, `libraries` the bundle of the vendor
    /// interface's libraries, and `servers` where the DNS servers the
    /// network gives are kept for whoever looks names up.
    pub fn start(cfg: Config, modules: Vec<PathBuf>, libraries: Option<PathBuf>, servers: Servers) -> Result<Worker> {
        let (inbox, asked) = worker::telling().context("make the WLAN thread's inbox")?;
        let back = inbox.clone();
        let worker = worker::Worker::start("wlan", move |tell| {
            let mut s = Station { cfg, modules, libraries, servers, state: Wlan::default(), running: None, back, tell };
            s.run(&asked);
        })?;
        Ok(Worker { inbox, worker })
    }

    pub fn send(&self, c: Command) {
        self.inbox.tell(Inbox::Command(c));
    }

    /// Readable while the screen has something to be told.
    pub fn fd(&self) -> RawFd {
        self.worker.fd()
    }

    /// How the WLAN stands now, and how fast data went over it in the last
    /// second, each if told since the last call.
    pub fn told(&self) -> (Option<Wlan>, Option<Traffic>) {
        let (mut wlan, mut traffic) = (None, None);
        for report in self.worker.events() {
            match report {
                Report::Wlan(w) => wlan = Some(w),
                Report::Traffic(t) => traffic = Some(t),
            }
        }
        (wlan, traffic)
    }
}

impl Drop for Worker {
    /// The WLAN goes off with the thread.
    fn drop(&mut self) {
        self.inbox.tell(Inbox::End);
    }
}

/// The supplicant running, and the address the network gave.
struct Running {
    child: Child,
    control: Control,
    monitor: Control,
    mac: [u8; 6],
    found: Vec<Bss>,
    lease: Option<Held>,
    /// The thread asking for an address or to keep one, and its number;
    /// what an earlier one answers is let go.
    asking: Option<(u64, Arc<AtomicBool>)>,
    asked: u64,
    /// The number of the last look at how far the network reaches; what an
    /// earlier one finds is let go.
    probed: u64,
    /// When to ask for an address again after the network gave none.
    retry_at: Option<Instant>,
    polled_at: Instant,
    /// What had gone over the interface when last counted, while it has an
    /// address.
    counted: Option<Counted>,
}

/// The interface's totals in and out, in bytes, and when they were read.
#[derive(Clone, Copy)]
struct Counted {
    at: Instant,
    rx: u64,
    tx: u64,
}

/// A lease, when it was given, and how far keeping it has come: 0 asks its
/// server at the renewal time, 1 any server at the rebinding time, 2 lets
/// it go when it runs out.
struct Held {
    lease: Lease,
    at: Instant,
    phase: u8,
}

impl Held {
    fn due(&self) -> Instant {
        let after = match self.phase {
            0 => self.lease.renew,
            1 => self.lease.rebind,
            _ => self.lease.seconds,
        };
        self.at + Duration::from_secs(after.into())
    }
}

struct Station {
    cfg: Config,
    modules: Vec<PathBuf>,
    libraries: Option<PathBuf>,
    servers: Servers,
    state: Wlan,
    running: Option<Running>,
    /// What a thread asking for an address, or looking how far the
    /// network reaches, answers to: the thread's own inbox.
    back: Teller<Inbox>,
    tell: Teller<Report>,
}

impl Station {
    fn run(&mut self, asked: &worker::Told<Inbox>) {
        let mut told = self.state.clone();
        loop {
            let mut fds = vec![libc::pollfd { fd: asked.fd(), events: libc::POLLIN, revents: 0 }];
            if let Some(r) = &self.running {
                fds.push(libc::pollfd { fd: r.monitor.fd(), events: libc::POLLIN, revents: 0 });
            }
            let timeout = self.next().map_or(-1, |at| at.saturating_duration_since(Instant::now()).as_millis().min(60_000) as i32);
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } < 0 {
                let e = std::io::Error::last_os_error();
                assert_eq!(e.kind(), std::io::ErrorKind::Interrupted, "poll the WLAN thread's inputs: {e}");
            }
            for message in asked.take() {
                match message {
                    Inbox::Command(c) => self.command(c),
                    Inbox::Address(n, answer) => self.addressed(n, answer),
                    Inbox::Reach(n, reach) => self.reached(n, reach),
                    Inbox::End => return self.off(),
                }
            }
            self.listen();
            self.timers();
            if self.state != told {
                told = self.state.clone();
                self.tell.tell(Report::Wlan(told.clone()));
            }
        }
    }

    /// The soonest a timer is due.
    fn next(&self) -> Option<Instant> {
        let r = self.running.as_ref()?;
        let poll = matches!(self.state.joined, Some(Joined { stage: Stage::Connected(_), .. })).then(|| r.polled_at + POLL);
        let count = r.lease.as_ref().map(|_| r.counted.map_or_else(Instant::now, |c| c.at + TRAFFIC));
        [r.lease.as_ref().filter(|_| r.asking.is_none()).map(Held::due), r.retry_at, poll, count].into_iter().flatten().min()
    }

    fn command(&mut self, c: Command) {
        match c {
            Command::On => self.on(),
            Command::Off => self.off(),
            Command::Scan => {
                if let Some(r) = &self.running {
                    // A scan under way answers FAIL-BUSY, and its results
                    // come all the same.
                    if let Err(e) = r.control.ask("SCAN") {
                        self.lost(e);
                    }
                }
            }
            Command::Join { ssid, name, security, password } => {
                self.unaddress();
                let mut joined = Joined { ssid, name, security, stage: Stage::Joining };
                if let Err(e) = self.join(&joined, &password) {
                    let _ = skyward_sys::kmsg(&format!("joining {} failed: {e:#}", joined.name));
                    joined.stage = Stage::Failed;
                }
                self.state.joined = Some(joined);
            }
            Command::Leave => {
                self.unaddress();
                if let Some(r) = &self.running
                    && let Err(e) = r.control.order("REMOVE_NETWORK all")
                {
                    self.lost(e);
                }
                self.state.joined = None;
            }
        }
    }

    fn on(&mut self) {
        if self.running.is_some() {
            return;
        }
        self.state.power = Power::Starting;
        self.tell.tell(Report::Wlan(self.state.clone()));
        match self.start() {
            Ok(r) => {
                self.running = Some(r);
                self.state.power = Power::On;
                self.command(Command::Scan);
            }
            Err(e) => {
                let _ = skyward_sys::kmsg(&format!("the WLAN did not come up: {e:#}"));
                self.state.power = Power::Failed(format!("{e:#}"));
            }
        }
    }

    fn start(&self) -> Result<Running> {
        let mut child = {
            let _guard = ASSET_LOCK.lock().unwrap();
            let (cfg, modules) = startup_assets(&self.cfg, &self.modules);
            bring_up(&cfg, &modules)?;
            start_supplicant(&cfg, self.libraries.as_deref())?
        };
        let socket = Path::new(HOME).join("sockets").join(&self.cfg.interface);
        let connected = (|| -> Result<(Control, Control)> {
            let control = Control::open(&socket)?;
            ensure!(control.ask("PING")?.trim_end() == "PONG", "wpa_supplicant does not answer PING");
            let monitor = Control::open(&socket)?;
            monitor.attach()?;
            Ok((control, monitor))
        })();
        let (control, monitor) = match connected {
            Ok(both) => both,
            Err(e) => {
                end(&mut child, None);
                return Err(e);
            }
        };
        let mac = iface::hardware_address(&self.cfg.interface)?;
        Ok(Running {
            child,
            control,
            monitor,
            mac,
            found: Vec::new(),
            lease: None,
            asking: None,
            asked: 0,
            probed: 0,
            retry_at: None,
            polled_at: Instant::now(),
            counted: None,
        })
    }

    fn off(&mut self) {
        self.unaddress();
        if let Some(mut r) = self.running.take() {
            end(&mut r.child, Some(&r.control));
        }
        if let Err(e) = iface::set_up(&self.cfg.interface, false) {
            let _ = skyward_sys::kmsg(&format!("{e:#}"));
        }
        self.state = Wlan::default();
    }

    /// The supplicant no longer answers: the WLAN is off, and why is said.
    fn lost(&mut self, e: anyhow::Error) {
        let _ = skyward_sys::kmsg(&format!("the WLAN went away: {e:#}"));
        self.off();
        self.state.power = Power::Failed(format!("{e:#}"));
    }

    fn join(&self, joined: &Joined, password: &str) -> Result<()> {
        let r = self.running.as_ref().context("the WLAN is off")?;
        r.control.order("REMOVE_NETWORK all")?;
        let id: u32 = r.control.ask("ADD_NETWORK")?.trim().parse().context("wpa_supplicant numbered the network with no number")?;
        // One the last scan did not see may hide its name, as one added by
        // hand may.
        let hidden = !r.found.iter().any(|b| b.ssid == joined.ssid);
        for c in supplicant::network_commands(id, &joined.ssid, joined.security, password, hidden)? {
            r.control.order(&c)?;
        }
        r.control.order(&format!("SELECT_NETWORK {id}"))
    }

    /// Read what the supplicant has told.
    fn listen(&mut self) {
        let Some(r) = &self.running else { return };
        let messages = match r.monitor.messages() {
            Ok(m) => m,
            Err(e) => return self.lost(e),
        };
        for m in messages {
            let Some(told) = supplicant::event(&m) else { continue };
            match told {
                Told::ScanResults => {
                    if let Err(e) = self.read_scan() {
                        return self.lost(e);
                    }
                }
                Told::ScanFailed => {}
                Told::Terminating => return self.lost(anyhow::anyhow!("wpa_supplicant ended")),
                other => self.joining(&other),
            }
        }
    }

    fn read_scan(&mut self) -> Result<()> {
        let r = self.running.as_mut().expect("scan results come from a supplicant running");
        let mut found = Vec::new();
        let mut first = 0;
        loop {
            let page = supplicant::bss_list(&r.control.ask(&supplicant::bss_command(first))?)?;
            let Some(last) = page.last() else { break };
            first = last.id + 1;
            found.extend(page);
        }
        self.state.networks = wlan::networks(&found);
        r.found = found;
        Ok(())
    }

    fn joining(&mut self, told: &Told) {
        let Some(j) = &mut self.state.joined else { return };
        match j.on(told) {
            Next::Show => {}
            Next::Address => self.ask_address(),
            Next::Unaddress => self.unaddress(),
            Next::Forget => {
                if let Some(r) = &self.running
                    && let Err(e) = r.control.order("REMOVE_NETWORK all")
                {
                    self.lost(e);
                }
            }
        }
    }

    /// Ask the network for an address, on a thread of its own.
    fn ask_address(&mut self) {
        let interface = self.cfg.interface.clone();
        let back = self.back.clone();
        let Some(r) = &mut self.running else { return };
        r.retry_at = None;
        if let Some((_, stop)) = r.asking.take() {
            stop.store(true, Ordering::Relaxed);
        }
        r.asked += 1;
        let n = r.asked;
        let stop = Arc::new(AtomicBool::new(false));
        r.asking = Some((n, stop.clone()));
        let mac = r.mac;
        let keeping = r.lease.as_ref().map(|h| (h.lease.clone(), h.phase));
        thread::spawn(move || {
            let answer = match keeping {
                None => dhcp::obtain(&interface, mac, &stop).map(Asked::Got),
                Some((lease, phase)) => dhcp::keep(&interface, mac, &lease, phase > 0, &stop).map(Asked::Kept),
            };
            back.tell(Inbox::Address(n, answer));
        });
    }

    fn addressed(&mut self, n: u64, answer: Result<Asked>) {
        let Some(r) = &mut self.running else { return };
        if r.asking.as_ref().map(|(m, _)| *m) != Some(n) {
            return;
        }
        r.asking = None;
        let lease = match answer {
            Ok(Asked::Got(lease)) | Ok(Asked::Kept(Kept::Kept(lease))) => lease,
            Ok(Asked::Kept(Kept::Unanswered)) => {
                if let Some(h) = &mut r.lease {
                    h.phase += 1;
                }
                return;
            }
            Ok(Asked::Kept(Kept::Refused)) => {
                self.unaddress();
                return self.ask_address();
            }
            Err(e) if e.is::<skyward_net::Stopped>() => return,
            Err(e) => {
                let _ = skyward_sys::kmsg(&format!("no address: {e:#}"));
                r.retry_at = Some(Instant::now() + RETRY);
                if let Some(j) = &mut self.state.joined {
                    j.stage = Stage::NoAddress(format!("{e:#}"));
                }
                return;
            }
        };
        let same = r.lease.as_ref().is_some_and(|h| (h.lease.address, h.lease.mask, h.lease.router) == (lease.address, lease.mask, lease.router));
        if !same
            && let Err(e) = iface::configure(&self.cfg.interface, lease.address, lease.mask, lease.router)
        {
            let _ = skyward_sys::kmsg(&format!("{e:#}"));
            r.retry_at = Some(Instant::now() + RETRY);
            if let Some(j) = &mut self.state.joined {
                j.stage = Stage::NoAddress(format!("{e:#}"));
            }
            return;
        }
        let _ = skyward_sys::kmsg(&format!(
            "{} has {} ({}) through {:?} for {} s, kept again after {} s",
            self.cfg.interface, lease.address, lease.mask, lease.router, lease.seconds, lease.renew
        ));
        *self.servers.lock().expect("the DNS servers are not held by a thread that panicked") = lease.dns.clone();
        let mut link = Link::new(&lease, r.mac);
        // An address kept keeps how far its network was found to reach; a
        // new one has it looked at.
        link.reach = match &self.state.joined {
            Some(Joined { stage: Stage::Connected(had), .. }) if same => had.reach.clone(),
            _ => None,
        };
        let look = link.reach.is_none().then(|| lease.dns.clone());
        r.lease = Some(Held { lease, at: Instant::now(), phase: 0 });
        if let Some(j) = &mut self.state.joined {
            j.stage = Stage::Connected(link);
        }
        if let Some(dns) = look {
            self.probe(dns);
        }
        self.poll_link();
    }

    /// Look how far the network joined reaches, on a thread of its own, the
    /// page's name looked up in the network's own DNS servers, `dns`.
    fn probe(&mut self, dns: Vec<Ipv4Addr>) {
        let (page, back) = (self.cfg.probe.clone(), self.back.clone());
        let Some(r) = &mut self.running else { return };
        r.probed += 1;
        let n = r.probed;
        thread::spawn(move || {
            let reach = reach::probe(&page, &dns);
            back.tell(Inbox::Reach(n, reach));
        });
    }

    fn reached(&mut self, n: u64, reach: Reach) {
        if self.running.as_ref().is_none_or(|r| r.probed != n) {
            return;
        }
        let Some(Joined { stage: Stage::Connected(link), .. }) = &mut self.state.joined else { return };
        let _ = skyward_sys::kmsg(&format!("the network on {} {reach}", self.cfg.interface));
        link.reach = Some(reach);
    }

    /// Give the address back, and stop asking for one or keeping it.
    fn unaddress(&mut self) {
        let Some(r) = &mut self.running else { return };
        r.retry_at = None;
        if let Some((_, stop)) = r.asking.take() {
            stop.store(true, Ordering::Relaxed);
        }
        if r.lease.take().is_some()
            && let Err(e) = iface::unconfigure(&self.cfg.interface)
        {
            let _ = skyward_sys::kmsg(&format!("{e:#}"));
        }
        // Nothing goes over a network left, and counting starts afresh on
        // the next one.
        if r.counted.take().is_some() {
            self.tell.tell(Report::Traffic(Traffic::default()));
        }
        self.servers.lock().expect("the DNS servers are not held by a thread that panicked").clear();
    }

    fn timers(&mut self) {
        let now = Instant::now();
        let Some(r) = &mut self.running else { return };
        if r.retry_at.is_some_and(|at| now >= at) {
            r.retry_at = None;
            return self.ask_address();
        }
        if r.asking.is_none()
            && let Some(h) = &r.lease
            && now >= h.due()
        {
            if h.phase >= 2 {
                // The lease ran out with no server to keep it.
                self.unaddress();
                if let Some(j) = &mut self.state.joined {
                    j.stage = Stage::Addressing;
                }
            }
            return self.ask_address();
        }
        if now >= r.polled_at + POLL {
            self.poll_link();
        }
        if let Some(r) = &self.running
            && r.lease.is_some()
            && r.counted.is_none_or(|c| now >= c.at + TRAFFIC)
        {
            self.count(now);
        }
    }

    /// Read what has gone over the interface, and tell how fast it went
    /// since the last reading.
    fn count(&mut self, now: Instant) {
        let stats = Path::new("/sys/class/net").join(&self.cfg.interface).join("statistics");
        let read = |name: &str| -> Result<u64> {
            let path = stats.join(name);
            let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
            text.trim().parse().with_context(|| format!("{} holds no count", path.display()))
        };
        let (rx, tx) = match (read("rx_bytes"), read("tx_bytes")) {
            (Ok(rx), Ok(tx)) => (rx, tx),
            (Err(e), _) | (_, Err(e)) => return self.lost(e),
        };
        let Some(r) = &mut self.running else { return };
        if let Some(c) = r.counted {
            let secs = now.duration_since(c.at).as_secs_f64();
            let rate = |total: u64, before: u64| (total.saturating_sub(before) as f64 / secs).round() as u64;
            self.tell.tell(Report::Traffic(Traffic { rx: rate(rx, c.rx), tx: rate(tx, c.tx) }));
        }
        r.counted = Some(Counted { at: now, rx, tx });
    }

    /// Read the network joined for its signal and speed.
    fn poll_link(&mut self) {
        let Some(r) = &mut self.running else { return };
        r.polled_at = Instant::now();
        let Some(Joined { stage: Stage::Connected(link), .. }) = &mut self.state.joined else { return };
        // A plain STATUS has Android's supplicant tell every listener again
        // that the network is connected; this one leaves that out.
        let (signal, status) = match (r.control.ask("SIGNAL_POLL"), r.control.ask("STATUS-NO_EVENTS")) {
            (Ok(signal), Ok(status)) => (signal, status),
            (Err(e), _) | (_, Err(e)) => return self.lost(e),
        };
        let fields = supplicant::fields(&signal);
        if let Some(rssi) = fields.get("RSSI").and_then(|v| v.parse().ok()) {
            link.signal = rssi;
        }
        if let Some(f) = fields.get("FREQUENCY").and_then(|v| v.parse().ok()) {
            link.frequency = f;
        }
        link.speed = fields.get("LINKSPEED").and_then(|v| v.parse().ok());
        link.generation = supplicant::fields(&status).get("wifi_generation").and_then(|v| v.parse().ok());
    }
}

fn startup_assets(cfg: &Config, modules: &[PathBuf]) -> (Config, Vec<PathBuf>) {
    let mut cfg = cfg.clone();
    let mut modules = modules.to_vec();
    let assets = Path::new(ASSETS);
    if !cfg.detached_libraries.is_empty() && assets.is_dir() {
        cfg.supplicant = assets.join("supplicant").to_string_lossy().into_owned();
        cfg.libraries.insert(0, assets.join("lib").to_string_lossy().into_owned());
        modules = vec![assets.join("modules")];
        for file in cfg.firmware.iter_mut().filter(|f| f.partition.is_none()) {
            file.path = assets.join("firmware").join(&file.name).to_string_lossy().into_owned();
        }
    }
    (cfg, modules)
}

/// Snapshot only the pieces of this radio that live on partitions about
/// to be overwritten. Never open persist or activate the radio to do so.
pub fn preserve(cfg: &Config, sources: &[String]) -> Result<()> {
    if cfg.detached_libraries.is_empty() {
        return Ok(());
    }
    let _guard = ASSET_LOCK.lock().unwrap();
    let assets = Path::new(ASSETS);
    if assets.is_dir() || !Path::new(&cfg.supplicant).try_exists()? {
        // An empty slot can still receive a new system over USB.
        return Ok(());
    }
    let parent = assets.parent().unwrap();
    let temp = tempfile::Builder::new().prefix(".wlan-").tempdir_in(parent)?;
    let dir = temp.path();
    fs::copy(&cfg.supplicant, dir.join("supplicant")).context("preserve the WLAN supplicant")?;
    let lib = dir.join("lib");
    fs::create_dir(&lib)?;
    for library in &cfg.detached_libraries {
        let name = Path::new(library).file_name().context("missing WLAN library name")?;
        fs::copy(library, lib.join(name)).with_context(|| format!("preserve {library}"))?;
    }
    for file in cfg.firmware.iter().filter(|f| f.partition.is_none()) {
        let target = dir.join("firmware").join(&file.name);
        fs::create_dir_all(target.parent().context("missing firmware directory")?)?;
        match fs::copy(&file.path, target) {
            Err(e) if file.optional && e.kind() == std::io::ErrorKind::NotFound => {}
            other => { other.with_context(|| format!("preserve {}", file.path))?; }
        }
    }
    let modules = dir.join("modules");
    fs::create_dir(&modules)?;
    let dirs = sources.iter().map(|s| skyward_modules::source_dir(s)).collect::<Result<Vec<_>>>()?;
    let mut deps = String::new();
    for name in &cfg.modules {
        let ko = format!("{name}.ko");
        let source = dirs.iter().find(|d| d.join(&ko).is_file())
            .ok_or(std::io::ErrorKind::NotFound).map_err(std::io::Error::from).with_context(|| format!("find {ko}"))?;
        let graph = skyward_modules::parse_dep(source)?;
        for member in graph.load_order(&[ko]) {
            let dest = modules.join(&member);
            if dest.exists() {
                continue;
            }
            let path = graph.resolve_path(&member).ok_or(std::io::ErrorKind::NotFound)
                .map_err(std::io::Error::from).with_context(|| format!("find {member} under {}", source.display()))?;
            // Installed modules can be symlinks into the vendor_boot ramdisk.
            fs::copy(&path, dest).with_context(|| format!("preserve {}", path.display()))?;
            if let Some(needs) = graph.deps.get(&member) {
                deps.push_str(&format!("{member}: {}\n", needs.join(" ")));
            }
        }
    }
    fs::write(modules.join("modules.dep"), deps)?;
    // Publish all assets together. A failed copy drops the temporary tree.
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
    fs::rename(dir, assets)?;
    Ok(())
}

/// Load the driver where its interface is not there yet, and bring the
/// interface up.
fn bring_up(cfg: &Config, modules: &[PathBuf]) -> Result<()> {
    let net = Path::new("/sys/class/net").join(&cfg.interface);
    if !net.exists() {
        for file in &cfg.firmware {
            crate::firmware::place(file)?;
        }
        for path in skyward_modules::load(modules, &cfg.modules)? {
            skyward_sys::kmsg(&format!("loaded {}", path.display()))?;
        }
        for w in &cfg.writes {
            fs::write(&w.path, &w.value).with_context(|| format!("write {} to {}", w.value, w.path))?;
        }
    }
    let until = Instant::now() + INTERFACE_WAIT;
    while !net.exists() {
        ensure!(Instant::now() < until, "the driver made no {} in {} seconds", cfg.interface, INTERFACE_WAIT.as_secs());
        thread::sleep(Duration::from_millis(100));
    }
    enable_when_ready(until, || iface::set_up(&cfg.interface, true))
}

/// Qualcomm can register wlan0 before it will accept IFF_UP, including
/// while the previous power-down is finishing.
fn enable_when_ready(until: Instant, mut enable: impl FnMut() -> Result<()>) -> Result<()> {
    loop {
        if let Err(e) = enable() {
            let busy = e.downcast_ref::<std::io::Error>().and_then(|e| e.raw_os_error()) == Some(libc::EBUSY);
            let left = until.saturating_duration_since(Instant::now());
            if !busy || left.is_zero() {
                return Err(e);
            }
            thread::sleep(left.min(Duration::from_millis(200)));
        } else {
            return Ok(());
        }
    }
}

/// Start the supplicant on the interface, and wait for its control socket.
fn start_supplicant(cfg: &Config, libraries: Option<&Path>) -> Result<Child> {
    let home = Path::new(HOME);
    let sockets = home.join("sockets");
    fs::create_dir_all(&sockets).with_context(|| format!("make {}", sockets.display()))?;
    fs::set_permissions(home, fs::Permissions::from_mode(0o755)).with_context(|| format!("open {} to the supplicant", home.display()))?;
    std::os::unix::fs::chown(&sockets, Some(WIFI), Some(WIFI)).with_context(|| format!("give {} to the supplicant", sockets.display()))?;
    fs::set_permissions(&sockets, fs::Permissions::from_mode(0o770)).with_context(|| format!("keep {} to the supplicant", sockets.display()))?;
    let settings = home.join("wpa_supplicant.conf");
    fs::write(&settings, format!("ctrl_interface={}\nupdate_config=0\np2p_disabled=1\npmf=1\nsae_pwe=2\n", sockets.display()))
        .with_context(|| format!("write {}", settings.display()))?;
    fs::set_permissions(&settings, fs::Permissions::from_mode(0o644)).with_context(|| format!("open {} to the supplicant", settings.display()))?;
    let socket = sockets.join(&cfg.interface);
    // One an earlier run left would answer nothing.
    if socket.exists() {
        fs::remove_file(&socket).with_context(|| format!("take away {}", socket.display()))?;
    }
    let mut path: Vec<String> = cfg.libraries.clone();
    if let Some(dir) = libraries {
        path.push(dir.to_string_lossy().into_owned());
    }
    let mut child = Process::new(&cfg.supplicant)
        .args(["-i", &cfg.interface, "-D", "nl80211", "-c"])
        .arg(&settings)
        .env("LD_LIBRARY_PATH", path.join(":"))
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("start {}", cfg.supplicant))?;
    let until = Instant::now() + SOCKET_WAIT;
    while !socket.exists() {
        if let Some(status) = child.try_wait().context("look at wpa_supplicant")? {
            bail!("wpa_supplicant ended as it started: {status}");
        }
        if Instant::now() >= until {
            end(&mut child, None);
            bail!("wpa_supplicant opened no control socket in {} seconds", SOCKET_WAIT.as_secs());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(child)
}

/// End the supplicant: asked to, where it can be, and killed after a while.
fn end(child: &mut Child, control: Option<&Control>) {
    if let Some(c) = control {
        let _ = c.ask("TERMINATE");
        let until = Instant::now() + END_WAIT;
        while Instant::now() < until {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    #[ignore = "requires sheng .306 recovery with the source slot mounted"]
    fn cached_radio_assets_remain_usable_after_vendor_disappears() -> Result<()> {
        use skyward_block::mount;
        use std::{os::unix::fs::MetadataExt, ptr};
        let cfg = skyward_config::DeviceConfig::parse(include_str!("../../../devices/sheng.toml"))?;
        ensure!(skyward_sys::prop("ro.product.device").as_deref() == Some("sheng"), "requires sheng");
        let wlan = cfg.wlan.unwrap();
        let sources = cfg.modules.sources;
        let dirs = sources.iter().map(|s| skyward_modules::source_dir(s)).collect::<Result<Vec<_>>>()?;
        let assets = Path::new(ASSETS);
        let run = assets.parent().unwrap();
        let vendor = Path::new("/vendor");
        let mask = |dir: &Path| mount::mount(Path::new("tmpfs"), dir, "tmpfs", &["size=96m".into()]);
        if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 ||
           unsafe { libc::mount(ptr::null(), c"/".as_ptr(), ptr::null(), libc::MS_REC | libc::MS_PRIVATE, ptr::null()) } != 0 {
            return Err(io::Error::last_os_error()).context("isolate the radio test's mounts");
        }
        mask(run)?;
        mask(vendor)?;
        preserve(&wlan, &sources)?;
        assert!(!assets.exists(), "an empty slot must still allow installation");
        mount::umount(vendor)?;
        let mut broken = wlan.clone();
        broken.detached_libraries.push("/vendor/lib64/skyward-qa-nonexistent.so".into());
        assert!(preserve(&broken, &sources).is_err());
        assert_eq!(fs::read_dir(run)?.count(), 0, "an incomplete cache must leave no files");
        assert_eq!(startup_assets(&wlan, &dirs).0.supplicant, wlan.supplicant);

        let since = Instant::now();
        preserve(&wlan, &sources)?;
        let elapsed = since.elapsed();
        let (cached, saved_dirs) = startup_assets(&wlan, &dirs);
        assert_eq!(Path::new(&cached.supplicant), assets.join("supplicant"));
        assert_eq!(saved_dirs, [assets.join("modules")]);
        let mut bytes = 0;
        let mut check_copy = |src: &Path, dst: &Path| -> Result<()> {
            ensure!(Process::new("/system/bin/cmp").arg(src).arg(dst).status()?.success(), "{} differs", dst.display());
            bytes += dst.metadata()?.len();
            Ok(())
        };
        check_copy(Path::new(&wlan.supplicant), Path::new(&cached.supplicant))?;
        for lib in &wlan.detached_libraries {
            let file = Path::new(lib);
            check_copy(file, &assets.join("lib").join(file.file_name().unwrap()))?;
        }
        for (src, dst) in wlan.firmware.iter().zip(&cached.firmware) {
            if src.partition.is_none() {
                check_copy(Path::new(&src.path), Path::new(&dst.path))?;
            } else {
                assert_eq!(src.path, dst.path);
                assert!(!assets.join("firmware").join(&src.name).exists());
            }
        }
        let cached_graph = skyward_modules::parse_dep(&saved_dirs[0])?;
        for driver in &wlan.modules {
            let root = [format!("{driver}.ko")];
            let src = dirs.iter().find(|d| d.join(&root[0]).is_file()).context("missing module")?;
            let graph = skyward_modules::parse_dep(src)?;
            let order = graph.load_order(&root);
            assert_eq!(order, cached_graph.load_order(&root));
            for name in order {
                check_copy(&graph.resolve_path(&name).unwrap(), &cached_graph.resolve_path(&name).unwrap())?;
            }
        }

        let vndk = crate::secure::libraries()?.context("missing VNDK APEX")?;
        mask(vendor)?;
        mask(Path::new("/vendor_dlkm"))?;
        assert!(!Path::new(&wlan.supplicant).exists());
        let inode = fs::metadata(&cached.supplicant)?.ino();
        preserve(&wlan, &sources)?;
        assert_eq!(fs::metadata(&cached.supplicant)?.ino(), inode);
        let mut libraries = cached.libraries;
        libraries.push(vndk.display().to_string());
        let list = Process::new("/system/bin/linker64").args(["--list", &cached.supplicant])
            .env("LD_LIBRARY_PATH", libraries.join(":")).output()?;
        ensure!(list.status.success(), "{}", String::from_utf8_lossy(&list.stderr));
        let dependencies = String::from_utf8(list.stdout)?;
        let mut from_cache = 0;
        for line in dependencies.lines() {
            let location = line.split_once(" => ").and_then(|(_, tail)| tail.split_whitespace().next()).context("unrecognized linker output")?;
            if Path::new(location).starts_with(assets.join("lib")) { from_cache += 1; }
            else { ensure!(location == "[vdso]" || location.starts_with("/system/") || Path::new(location).starts_with(&vndk), "{location}"); }
        }
        assert_eq!(from_cache, wlan.detached_libraries.len());
        println!("WLAN preservation: {bytes} asset bytes + {} dependency-table bytes, {elapsed:?}, {} module files, {} linker entries ({} cached vendor libraries)",
                 fs::metadata(saved_dirs[0].join("modules.dep"))?.len(), cached_graph.deps.len(), dependencies.lines().count(), from_cache);
        Ok(())
    }

    #[test]
    #[ignore = "requires Skyward with WLAN switched off and nearby access points"]
    fn scans_after_cold_start_and_two_quick_reopens() -> Result<()> {
        let cfg = skyward_config::DeviceConfig::load("/skyward/device.toml")?;
        let wlan = cfg.wlan.context("no WLAN configured")?;
        ensure!(!Path::new("/sys/class/net").join(&wlan.interface).exists(), "start in a fresh recovery with WLAN off");
        let modules = cfg.modules.sources.iter().map(|s| skyward_modules::source_dir(s)).collect::<Result<_>>()?;
        let worker = Worker::start(wlan, modules, crate::secure::libraries()?, Servers::default())?;
        for cycle in 1..=3 {
            for (command, power) in [(Command::On, Power::On), (Command::Off, Power::Off)] {
                worker.send(command);
                let until = Instant::now() + Duration::from_secs(45);
                loop {
                    if let (Some(state), _) = worker.told() {
                        if let Power::Failed(why) = &state.power { bail!("{why}"); }
                        if state.power == power && (power == Power::Off || !state.networks.is_empty()) {
                            println!("cycle {cycle}: {power:?}, {} networks", state.networks.len());
                            break;
                        }
                    }
                    ensure!(Instant::now() < until, "cycle {cycle} did not reach {power:?}");
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn retries_a_busy_interface_until_the_driver_accepts_it() {
        let mut calls = 0;
        enable_when_ready(Instant::now() + Duration::from_secs(3), || {
            calls += 1;
            if calls < 3 { Err(io::Error::from_raw_os_error(libc::EBUSY)).context("bring wlan0 up") } else { Ok(()) }
        }).unwrap();
        assert_eq!(calls, 3);
    }

    #[test]
    fn reports_other_errors_and_preserves_the_last_busy_error_at_timeout() {
        for (errno, wait) in [(libc::EPERM, INTERFACE_WAIT), (libc::EBUSY, Duration::ZERO)] {
            let mut calls = 0;
            let err = enable_when_ready(Instant::now() + wait, || {
                calls += 1;
                Err(io::Error::from_raw_os_error(errno)).context("bring wlan0 up")
            }).unwrap_err();
            assert_eq!(calls, 1);
            assert_eq!(err.downcast_ref::<io::Error>().unwrap().raw_os_error(), Some(errno));
        }
    }
}
