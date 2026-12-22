# tablet-power-guard

A lightweight, event-driven Rust daemon (`~1.2 MB` ARM64 binary, `~2.7 MB` RSS) paired with a minimal GNOME Shell 50 companion extension (`lock-stay-lit@local`) that cleanly decouples **display blanking (`PowerSaveMode`)**, **lock screen**, and **system `s2idle` suspend** on Linux tablets (tested on **OnePlus Pad 2 Pro / Snapdragon 8 Elite / Ubuntu 26.04 / GNOME 50 Wayland**).

## Why?

On mainline Linux tablets with Qualcomm PMIC fast charging (`qcom-battmgr-charge`) and GNOME Wayland:
1. Wired charging holds a kernel wakeup source (`qcom-battmgr-charge`), causing `power-button-action='suspend'` to flash black and immediately bounce back on.
2. GNOME's `screenShield.js` hardcodes `fadeToBlack: true` and emits `ActiveChanged(true)` immediately on `Lock()`, causing `gsd-power` to synchronously cut DSI panel & touch IC power (`PowerSaveMode = 3`) even when you want a smartphone/tablet-style "press power to lock while staying lit, press again or wait 15s to blank".
3. Magnetic keyboard cover Hall sensors (`SW_LID`) need edge-triggered debouncing and lid-aware charger wake handling so plugging in a charger while closed never lights up the covered screen or resumes media playback.

## Features

- **Decoupled Display & Suspend**: Uses `org.gnome.Mutter.DisplayConfig.PowerSaveMode` (`3` = panel/backlight/touch OFF, `0` = ON) independently from `s2idle`.
- **Zero-Flicker 3-State Power Button (`pmic_pwrkey`)**:
  - Unlocked + Lit → Short press (`< 1.5s`): pauses MPRIS media and locks screen **without** black fade or `gsd-power` panel bounce.
  - Locked + Lit → Short press: blanks display immediately.
  - Blanked → Short press: wakes display & clears lock-screen lightbox immediately (snapshots state on key press before Mutter wakes the panel).
  - Long press (`>= 1.5s`): ignored to preserve hardware/system force power-off.
- **15s Lock-Screen Idle Blanking**: Event-driven via `org.gnome.Mutter.IdleMonitor` (`t0 + 15000ms` baseline offset to prevent instant blanking if previously idle; extends 15s on any touch/input).
- **Battery & AC Policies**:
  - On battery: enters `s2idle` (`logind.Suspend(false)`) exactly **3 minutes** after screen blanking.
  - On AC/USB power: **never suspends** (keeps fast charging and SSH/background tasks alive).
  - Plugging in charger while blanked/suspended: wakes to lock screen if lid is open (auto-blanks after 15s); stays blank and muted if lid is closed.
- **Magnetic Cover (`SW_LID`)**: 200ms debounced edge-triggered close → immediate pause + lock + blank; open → immediate wake; never re-blanks on external wake (`PowerSaveMode == 0`) to prevent lockout.
- **MPRIS Auto-Pause**: Automatically pauses all `org.mpris.MediaPlayer2.*` players on lock, blank, lid close, or sleep.

## Architecture

- **`src/main.rs`** (`tablet-power-guard`): Single-threaded `tokio` + pure-Rust `zbus` daemon. Reads `/dev/input/event*` (`pmic_pwrkey`) non-blockingly via `AsyncFd` with minimal `uaccess` permissions (no root daemon, no `input` group).
- **`gnome-extension/lock-stay-lit@local/`**: Minimal GNOME Shell 50 extension (`session-modes: ["user", "unlock-dialog"]`) exporting `local.TabletPower.Shell` (`/local/TabletPower/Shell`) with:
  - `LockStayLit() -> b` — locks with `fadeToBlack: false` and defers `_setActive(true)` to prevent `gsd-power` panel flicker.
  - `MarkScreenSaverActive() -> b` — called when actually blanking so `logind` sleep inhibitors are released cleanly.
  - `WakeLockScreen() -> b` — turns off lock-screen lightboxes and emits `wake-up-screen`.
  - `IsLocked() -> b` & `LockedChanged(b)` — exposes real `Main.screenShield.locked` state.

## Build (Cross-Compile for ARM64)

```bash
sudo apt-get install -y gcc-aarch64-linux-gnu
rustup target add aarch64-unknown-linux-gnu
cargo build --release --target aarch64-unknown-linux-gnu
```

Output binary: `target/aarch64-unknown-linux-gnu/release/tablet-power-guard` (~1.2 MB stripped).

## Install on Tablet

1. **Install udev & logind rules** (root):
   ```bash
   sudo install -m 644 config/udev/70-pmic-pwrkey-uaccess.rules /etc/udev/rules.d/
   sudo install -m 644 config/logind/96-lid-holdoff.conf /etc/systemd/logind.conf.d/
   sudo udevadm control --reload-rules && sudo udevadm trigger -s input
   sudo systemctl reload systemd-logind
   ```
2. **Configure GNOME power settings** (desktop user):
   ```bash
   gsettings set org.gnome.settings-daemon.plugins.power power-button-action 'nothing'
   gsettings set org.gnome.settings-daemon.plugins.power sleep-inactive-ac-type 'nothing'
   gsettings set org.gnome.settings-daemon.plugins.power sleep-inactive-battery-type 'nothing'
   ```
3. **Install GNOME Shell extension & binary**:
   ```bash
   mkdir -p ~/.local/bin ~/.local/share/gnome-shell/extensions ~/.config/systemd/user
   install -m 755 tablet-power-guard ~/.local/bin/tablet-power-guard
   cp -r gnome-extension/lock-stay-lit@local ~/.local/share/gnome-shell/extensions/
   install -m 644 config/systemd/tablet-lid-charge-guard.service ~/.config/systemd/user/
   systemctl --user daemon-reload
   systemctl --user enable --now tablet-lid-charge-guard.service
   ```
4. **Log out and log back in** once so GNOME Shell discovers `lock-stay-lit@local`, then enable it (`gnome-extensions enable lock-stay-lit@local` or pre-add to `org.gnome.shell enabled-extensions`).

## License

MIT
