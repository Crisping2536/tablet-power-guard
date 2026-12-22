use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;
use tokio::time::{sleep, sleep_until, Instant as TokioInstant};
use zbus::{Connection, proxy};

const EV_KEY: u16 = 1;
const KEY_POWER: u16 = 116;
const SHORT_PRESS_MAX: Duration = Duration::from_millis(1500);
const LID_DEBOUNCE: Duration = Duration::from_millis(200);
const PWRKEY_GUARD: Duration = Duration::from_secs(3);
const LOCK_IDLE_MS: u64 = 15_000;
const BATTERY_S2IDLE_DELAY: Duration = Duration::from_secs(180);
const CLOSED_LID_RECHECK: Duration = Duration::from_millis(500);

#[proxy(
    interface = "org.gnome.Mutter.DisplayConfig",
    default_service = "org.gnome.Mutter.DisplayConfig",
    default_path = "/org/gnome/Mutter/DisplayConfig"
)]
trait DisplayConfig {
    #[zbus(property)]
    fn power_save_mode(&self) -> zbus::Result<i32>;

    #[zbus(property)]
    fn set_power_save_mode(&self, mode: i32) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.gnome.ScreenSaver",
    default_service = "org.gnome.ScreenSaver",
    default_path = "/org/gnome/ScreenSaver"
)]
trait ScreenSaver {
    fn get_active(&self) -> zbus::Result<bool>;
    fn lock(&self) -> zbus::Result<()>;

    #[zbus(signal)]
    fn active_changed(&self, active: bool) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.gnome.Mutter.IdleMonitor",
    default_service = "org.gnome.Mutter.IdleMonitor",
    default_path = "/org/gnome/Mutter/IdleMonitor/Core"
)]
trait IdleMonitor {
    fn get_idletime(&self) -> zbus::Result<u64>;
    fn add_idle_watch(&self, interval: u64) -> zbus::Result<u32>;
    fn add_user_active_watch(&self) -> zbus::Result<u32>;
    fn remove_watch(&self, id: u32) -> zbus::Result<()>;

    #[zbus(signal)]
    fn watch_fired(&self, id: u32) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
trait LoginManager {
    #[zbus(property)]
    fn lid_closed(&self) -> zbus::Result<bool>;

    fn suspend(&self, interactive: bool) -> zbus::Result<()>;

    #[zbus(signal)]
    fn prepare_for_sleep(&self, start: bool) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.freedesktop.UPower",
    default_service = "org.freedesktop.UPower",
    default_path = "/org/freedesktop/UPower"
)]
trait UPower {
    #[zbus(property)]
    fn on_battery(&self) -> zbus::Result<bool>;
}

#[proxy(
    interface = "org.mpris.MediaPlayer2.Player",
    default_path = "/org/mpris/MediaPlayer2"
)]
trait MprisPlayer {
    fn pause(&self) -> zbus::Result<()>;
}

#[proxy(
    interface = "local.TabletPower.Shell",
    default_service = "local.TabletPower.Shell",
    default_path = "/local/TabletPower/Shell"
)]
trait TabletPowerShell {
    fn lock_stay_lit(&self) -> zbus::Result<bool>;
    fn mark_screen_saver_active(&self) -> zbus::Result<bool>;
    fn wake_lock_screen(&self) -> zbus::Result<bool>;
    fn is_locked(&self) -> zbus::Result<bool>;

    #[zbus(signal)]
    fn locked_changed(&self, locked: bool) -> zbus::Result<()>;
}

fn find_pwrkey_device() -> PathBuf {
    if let Ok(entries) = fs::read_dir("/sys/class/input") {
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("event"))
            .collect();
        names.sort();
        for ev in names {
            let name_path = format!("/sys/class/input/{ev}/device/name");
            if let Ok(name) = fs::read_to_string(&name_path) {
                if name.trim() == "pmic_pwrkey" {
                    return PathBuf::from(format!("/dev/input/{ev}"));
                }
            }
        }
    }
    PathBuf::from("/dev/input/event0")
}

#[derive(Debug, Clone, Copy)]
enum PwrKeyEvent {
    Pressed,
    ShortReleased,
}

async fn pwrkey_task(tx: mpsc::UnboundedSender<PwrKeyEvent>) {
    loop {
        let dev_path = find_pwrkey_device();
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(0o4000) // O_NONBLOCK on Linux (both x86_64 & aarch64)
            .open(&dev_path);

        let file = match file {
            Ok(f) => {
                eprintln!("[pwrkey] listening on {}", dev_path.display());
                f
            }
            Err(err) => {
                eprintln!("[pwrkey] failed to open {}: {err}, retrying in 5s", dev_path.display());
                sleep(Duration::from_secs(5)).await;
                continue;
            }
        };

        let async_fd = match AsyncFd::new(file) {
            Ok(afd) => afd,
            Err(err) => {
                eprintln!("[pwrkey] AsyncFd error: {err}, retrying in 5s");
                sleep(Duration::from_secs(5)).await;
                continue;
            }
        };

        if let Err(err) = read_pwrkey_loop(async_fd, &tx).await {
            eprintln!("[pwrkey] read loop ended: {err}, reopening in 3s");
            sleep(Duration::from_secs(3)).await;
        }
    }
}

async fn read_pwrkey_loop(
    mut async_fd: AsyncFd<File>,
    tx: &mpsc::UnboundedSender<PwrKeyEvent>,
) -> io::Result<()> {
    // Linux 64-bit struct input_event is 24 bytes: i64 tv_sec, i64 tv_usec, u16 type, u16 code, i32 value
    let mut buf = [0u8; 24 * 16];
    let mut pressed_at: Option<Instant> = None;

    loop {
        let mut guard = async_fd.readable_mut().await?;
        match guard.try_io(|inner| inner.get_mut().read(&mut buf)) {
            Ok(Ok(0)) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
            Ok(Ok(n)) => {
                for chunk in buf[..n].chunks_exact(24) {
                    let ev_type = u16::from_ne_bytes([chunk[16], chunk[17]]);
                    let ev_code = u16::from_ne_bytes([chunk[18], chunk[19]]);
                    let ev_val = i32::from_ne_bytes([chunk[20], chunk[21], chunk[22], chunk[23]]);

                    if ev_type == EV_KEY && ev_code == KEY_POWER {
                        if ev_val == 1 {
                            pressed_at = Some(Instant::now());
                            let _ = tx.send(PwrKeyEvent::Pressed);
                        } else if ev_val == 0 {
                            if let Some(t0) = pressed_at.take() {
                                let dur = t0.elapsed();
                                if dur < SHORT_PRESS_MAX {
                                    let _ = tx.send(PwrKeyEvent::ShortReleased);
                                } else {
                                    eprintln!("[pwrkey] long press ({dur:?}) ignored");
                                }
                            }
                        }
                    }
                }
            }
            Ok(Err(e)) => return Err(e),
            Err(_would_block) => continue,
        }
    }
}

async fn pause_all_mpris(session: &Connection) {
    let Ok(dbus) = zbus::fdo::DBusProxy::new(session).await else {
        return;
    };
    let Ok(names) = dbus.list_names().await else {
        return;
    };
    for name in names {
        let s = name.as_str();
        if s.starts_with("org.mpris.MediaPlayer2.") {
            if let Ok(player) = MprisPlayerProxy::builder(session)
                .destination(s.to_owned())
                .and_then(|b| Ok(b))
            {
                if let Ok(p) = player.build().await {
                    if let Err(err) = p.pause().await {
                        eprintln!("[mpris] pause {s} failed: {err}");
                    } else {
                        eprintln!("[mpris] paused {s}");
                    }
                }
            }
        }
    }
}

struct GuardState<'a> {
    session: &'a Connection,
    display: DisplayConfigProxy<'a>,
    screensaver: ScreenSaverProxy<'a>,
    shell_helper: TabletPowerShellProxy<'a>,
    idle: IdleMonitorProxy<'a>,
    login: LoginManagerProxy<'a>,
    upower: UPowerProxy<'a>,

    screen_off: bool,
    locked: bool,
    lid_closed: bool,
    on_battery: bool,

    last_pwrkey_wake: Option<Instant>,
    pressed_snapshot: Option<(bool, bool)>,
    lid_debounce_deadline: Option<TokioInstant>,
    battery_s2idle_deadline: Option<TokioInstant>,
    closed_lid_recheck_deadline: Option<TokioInstant>,

    idle_watch_id: Option<u32>,
    active_watch_id: Option<u32>,
}

impl<'a> GuardState<'a> {
    fn pwrkey_recently_woke(&self) -> bool {
        self.last_pwrkey_wake
            .map(|t| t.elapsed() < PWRKEY_GUARD)
            .unwrap_or(false)
    }

    async fn query_locked(&self) -> bool {
        if let Ok(locked) = self.shell_helper.is_locked().await {
            return locked;
        }
        self.screensaver.get_active().await.unwrap_or(self.locked)
    }

    async fn disarm_lock_idle_watch(&mut self) {
        if let Some(id) = self.idle_watch_id.take() {
            let _ = self.idle.remove_watch(id).await;
        }
        if let Some(id) = self.active_watch_id.take() {
            let _ = self.idle.remove_watch(id).await;
        }
    }

    async fn arm_lock_idle_watch(&mut self, use_current_offset: bool) {
        self.disarm_lock_idle_watch().await;
        if self.screen_off || !self.locked {
            return;
        }
        let target_ms = if use_current_offset {
            let t0 = self.idle.get_idletime().await.unwrap_or(0);
            t0.saturating_add(LOCK_IDLE_MS)
        } else {
            LOCK_IDLE_MS
        };
        match self.idle.add_idle_watch(target_ms).await {
            Ok(id) => self.idle_watch_id = Some(id),
            Err(err) => eprintln!("[idle] add_idle_watch({target_ms}) failed: {err}"),
        }
        match self.idle.add_user_active_watch().await {
            Ok(id) => self.active_watch_id = Some(id),
            Err(err) => eprintln!("[idle] add_user_active_watch failed: {err}"),
        }
    }

    fn sync_battery_s2idle_timer(&mut self) {
        if self.screen_off && self.on_battery {
            if self.battery_s2idle_deadline.is_none() {
                eprintln!("[timer] armed battery s2idle in {}s", BATTERY_S2IDLE_DELAY.as_secs());
                self.battery_s2idle_deadline = Some(TokioInstant::now() + BATTERY_S2IDLE_DELAY);
            }
        } else if self.battery_s2idle_deadline.take().is_some() {
            eprintln!("[timer] cancelled battery s2idle");
        }
    }

    async fn blank_screen(&mut self, reason: &str) {
        eprintln!("[display] blanking screen ({reason})");
        self.disarm_lock_idle_watch().await;
        pause_all_mpris(self.session).await;
        if let Err(err) = self.display.set_power_save_mode(3).await {
            eprintln!("[display] set_power_save_mode(3) failed: {err}");
        }
        if self.locked {
            let _ = self.shell_helper.mark_screen_saver_active().await;
        }
        self.screen_off = true;
        self.sync_battery_s2idle_timer();
    }

    async fn wake_screen(&mut self, reason: &str, from_pwrkey: bool) {
        eprintln!("[display] waking screen ({reason})");
        self.battery_s2idle_deadline = None;
        self.closed_lid_recheck_deadline = None;
        if from_pwrkey {
            self.last_pwrkey_wake = Some(Instant::now());
        }
        if let Err(err) = self.display.set_power_save_mode(0).await {
            eprintln!("[display] set_power_save_mode(0) failed: {err}");
        }
        if let Err(err) = self.shell_helper.wake_lock_screen().await {
            eprintln!("[shell] WakeLockScreen() unavailable: {err}");
        }
        self.screen_off = false;
        self.locked = self.query_locked().await;
        if self.locked {
            self.arm_lock_idle_watch(true).await;
        }
    }

    fn handle_pwrkey_pressed(&mut self) {
        // Snapshot before Mutter/libinput reacts to KEY_POWER press
        self.pressed_snapshot = Some((self.screen_off, self.locked));
    }

    async fn handle_pwrkey_short_press(&mut self) {
        let (was_off, was_locked) = self
            .pressed_snapshot
            .take()
            .unwrap_or((self.screen_off, self.locked));

        if was_off {
            self.wake_screen("pwrkey-wake", true).await;
        } else if !was_locked {
            eprintln!("[pwrkey] unlocked -> locking screen (staying lit, zero-flicker)");
            pause_all_mpris(self.session).await;
            match self.shell_helper.lock_stay_lit().await {
                Ok(true) => {}
                Ok(false) => {
                    eprintln!("[shell] LockStayLit() returned false, falling back to ScreenSaver.Lock()");
                    let _ = self.screensaver.lock().await;
                }
                Err(err) => {
                    eprintln!("[shell] LockStayLit() failed ({err}), falling back to ScreenSaver.Lock()");
                    let _ = self.screensaver.lock().await;
                }
            }
            self.locked = true;
            self.arm_lock_idle_watch(true).await;
        } else {
            self.blank_screen("pwrkey-lock-to-blank").await;
        }
    }

    async fn handle_power_save_changed(&mut self, mode: i32) {
        let new_off = mode != 0;
        if new_off == self.screen_off {
            return;
        }
        eprintln!("[display] external PowerSaveMode -> {mode}");
        self.screen_off = new_off;
        if self.screen_off {
            self.disarm_lock_idle_watch().await;
            pause_all_mpris(self.session).await;
            self.sync_battery_s2idle_timer();
        } else {
            // Never force re-blank on external wake!
            self.battery_s2idle_deadline = None;
            self.locked = self.query_locked().await;
            if self.locked {
                self.arm_lock_idle_watch(true).await;
            }
        }
    }

    async fn handle_lock_state_changed(&mut self, source: &str, locked: bool) {
        if locked == self.locked {
            return;
        }
        eprintln!("[{source}] locked -> {locked}");
        self.locked = locked;
        if locked {
            pause_all_mpris(self.session).await;
            if !self.screen_off {
                self.arm_lock_idle_watch(true).await;
            }
        } else {
            self.disarm_lock_idle_watch().await;
        }
    }

    async fn handle_watch_fired(&mut self, id: u32) {
        if self.active_watch_id == Some(id) {
            self.active_watch_id = None;
            if !self.screen_off && self.locked {
                // User interacted on lock screen -> extend 15s from now
                self.arm_lock_idle_watch(false).await;
            }
        } else if self.idle_watch_id == Some(id) {
            self.idle_watch_id = None;
            if !self.screen_off && self.locked {
                self.blank_screen("lock-idle-15s").await;
            }
        }
    }

    async fn handle_on_battery_changed(&mut self, new_on_battery: bool) {
        let prev = self.on_battery;
        self.on_battery = new_on_battery;
        eprintln!("[power] OnBattery: {prev} -> {new_on_battery}");
        self.sync_battery_s2idle_timer();

        // Transition: discharging -> charging
        if prev && !new_on_battery {
            if let Ok(lid) = self.login.lid_closed().await {
                self.lid_closed = lid;
            }
            if !self.lid_closed && self.screen_off {
                self.wake_screen("charge-started", false).await;
            } else if self.lid_closed {
                eprintln!("[power] charging started with lid closed -> keeping screen off");
            }
        }
    }

    async fn handle_lid_changed(&mut self, new_closed: bool) {
        let prev = self.lid_closed;
        self.lid_closed = new_closed;
        eprintln!("[lid] LidClosed: {prev} -> {new_closed}");
        if !prev && new_closed {
            self.lid_debounce_deadline = Some(TokioInstant::now() + LID_DEBOUNCE);
        } else if prev && !new_closed {
            self.lid_debounce_deadline = None;
            self.closed_lid_recheck_deadline = None;
            if self.screen_off {
                self.wake_screen("lid-open", false).await;
            }
        }
    }

    async fn handle_lid_debounce_fired(&mut self) {
        self.lid_debounce_deadline = None;
        if let Ok(lid) = self.login.lid_closed().await {
            self.lid_closed = lid;
        }
        if !self.lid_closed || self.pwrkey_recently_woke() {
            return;
        }
        pause_all_mpris(self.session).await;
        let _ = self.screensaver.lock().await;
        self.locked = true;
        self.blank_screen("lid-close").await;
    }

    async fn handle_prepare_for_sleep(&mut self, start: bool) {
        eprintln!("[sleep] PrepareForSleep({start})");
        if start {
            self.battery_s2idle_deadline = None;
            self.closed_lid_recheck_deadline = None;
            self.disarm_lock_idle_watch().await;
            pause_all_mpris(self.session).await;
            return;
        }

        // Resumed from s2idle
        if let Ok(lid) = self.login.lid_closed().await {
            self.lid_closed = lid;
        }
        if let Ok(batt) = self.upower.on_battery().await {
            self.on_battery = batt;
        }
        if let Ok(mode) = self.display.power_save_mode().await {
            self.screen_off = mode != 0;
        }
        self.locked = self.query_locked().await;

        if self.lid_closed {
            if !self.pwrkey_recently_woke() {
                pause_all_mpris(self.session).await;
                let _ = self.screensaver.lock().await;
                self.locked = true;
                self.blank_screen("resume-lid-closed").await;
                self.closed_lid_recheck_deadline = Some(TokioInstant::now() + CLOSED_LID_RECHECK);
            }
        } else {
            // Resumed with lid open (e.g. charger plugged in, power key, or lid opened)
            if self.screen_off {
                self.wake_screen("resume-open", false).await;
            } else if self.locked {
                self.arm_lock_idle_watch(true).await;
            }
            self.sync_battery_s2idle_timer();
        }
    }

    async fn handle_closed_lid_recheck(&mut self) {
        self.closed_lid_recheck_deadline = None;
        if let Ok(lid) = self.login.lid_closed().await {
            self.lid_closed = lid;
        }
        if self.lid_closed && !self.pwrkey_recently_woke() {
            if let Ok(mode) = self.display.power_save_mode().await {
                if mode == 0 {
                    self.blank_screen("resume-lid-recheck").await;
                }
            }
        }
    }

    async fn handle_battery_s2idle_fired(&mut self) {
        self.battery_s2idle_deadline = None;
        if let Ok(batt) = self.upower.on_battery().await {
            self.on_battery = batt;
        }
        if let Ok(mode) = self.display.power_save_mode().await {
            self.screen_off = mode != 0;
        }
        if self.screen_off && self.on_battery {
            eprintln!("[sleep] battery screen-off 3m reached -> Suspend(false)");
            pause_all_mpris(self.session).await;
            if let Err(err) = self.login.suspend(false).await {
                eprintln!("[sleep] Suspend(false) failed: {err}");
            }
        }
    }
}

async fn sleep_opt(deadline: Option<TokioInstant>) {
    match deadline {
        Some(d) => sleep_until(d).await,
        None => std::future::pending::<()>().await,
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let session = Connection::session().await?;
    let system = Connection::system().await?;

    let display = DisplayConfigProxy::new(&session).await?;
    let screensaver = ScreenSaverProxy::new(&session).await?;
    let shell_helper = TabletPowerShellProxy::new(&session).await?;
    let idle = IdleMonitorProxy::new(&session).await?;
    let login = LoginManagerProxy::new(&system).await?;
    let upower = UPowerProxy::new(&system).await?;

    let screen_off = display.power_save_mode().await.unwrap_or(0) != 0;
    let locked = match shell_helper.is_locked().await {
        Ok(v) => v,
        Err(_) => screensaver.get_active().await.unwrap_or(false),
    };
    let lid_closed = login.lid_closed().await.unwrap_or(false);
    let on_battery = upower.on_battery().await.unwrap_or(false);

    eprintln!(
        "[init] tablet-power-guard started (screen_off={screen_off}, locked={locked}, lid_closed={lid_closed}, on_battery={on_battery})"
    );

    let mut state = GuardState {
        session: &session,
        display,
        screensaver,
        shell_helper,
        idle,
        login,
        upower,
        screen_off,
        locked,
        lid_closed,
        on_battery,
        last_pwrkey_wake: None,
        pressed_snapshot: None,
        lid_debounce_deadline: None,
        battery_s2idle_deadline: None,
        closed_lid_recheck_deadline: None,
        idle_watch_id: None,
        active_watch_id: None,
    };

    if !state.screen_off && state.locked {
        state.arm_lock_idle_watch(true).await;
    }
    state.sync_battery_s2idle_timer();

    let mut power_save_stream = state.display.receive_power_save_mode_changed().await;
    let mut ss_stream = state.screensaver.receive_active_changed().await?;
    let mut locked_stream = state.shell_helper.receive_locked_changed().await?;
    let mut idle_stream = state.idle.receive_watch_fired().await?;
    let mut lid_stream = state.login.receive_lid_closed_changed().await;
    let mut sleep_stream = state.login.receive_prepare_for_sleep().await?;
    let mut batt_stream = state.upower.receive_on_battery_changed().await;

    let (pwr_tx, mut pwr_rx) = mpsc::unbounded_channel();
    tokio::spawn(pwrkey_task(pwr_tx));

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    loop {
        tokio::select! {
            Some(ev) = pwr_rx.recv() => {
                match ev {
                    PwrKeyEvent::Pressed => state.handle_pwrkey_pressed(),
                    PwrKeyEvent::ShortReleased => state.handle_pwrkey_short_press().await,
                }
            }
            Some(change) = power_save_stream.next() => {
                if let Ok(mode) = change.get().await {
                    state.handle_power_save_changed(mode).await;
                }
            }
            Some(sig) = locked_stream.next() => {
                if let Ok(args) = sig.args() {
                    state.handle_lock_state_changed("shell", args.locked).await;
                }
            }
            Some(sig) = ss_stream.next() => {
                if let Ok(args) = sig.args() {
                    state.handle_lock_state_changed("screensaver", args.active).await;
                }
            }
            Some(sig) = idle_stream.next() => {
                if let Ok(args) = sig.args() {
                    state.handle_watch_fired(args.id).await;
                }
            }
            Some(change) = lid_stream.next() => {
                if let Ok(closed) = change.get().await {
                    state.handle_lid_changed(closed).await;
                }
            }
            Some(sig) = sleep_stream.next() => {
                if let Ok(args) = sig.args() {
                    state.handle_prepare_for_sleep(args.start).await;
                }
            }
            Some(change) = batt_stream.next() => {
                if let Ok(on_batt) = change.get().await {
                    state.handle_on_battery_changed(on_batt).await;
                }
            }
            _ = sleep_opt(state.lid_debounce_deadline) => {
                state.handle_lid_debounce_fired().await;
            }
            _ = sleep_opt(state.closed_lid_recheck_deadline) => {
                state.handle_closed_lid_recheck().await;
            }
            _ = sleep_opt(state.battery_s2idle_deadline) => {
                state.handle_battery_s2idle_fired().await;
            }
            _ = sigterm.recv() => {
                eprintln!("[exit] SIGTERM received");
                break;
            }
            _ = sigint.recv() => {
                eprintln!("[exit] SIGINT received");
                break;
            }
        }
    }

    state.disarm_lock_idle_watch().await;
    Ok(())
}
