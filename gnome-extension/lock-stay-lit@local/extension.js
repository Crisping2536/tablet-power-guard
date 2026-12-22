import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const IFACE_XML = `
<node>
  <interface name="local.TabletPower.Shell">
    <method name="LockStayLit">
      <arg type="b" direction="out" name="ok"/>
    </method>
    <method name="MarkScreenSaverActive">
      <arg type="b" direction="out" name="ok"/>
    </method>
    <method name="WakeLockScreen">
      <arg type="b" direction="out" name="ok"/>
    </method>
    <method name="IsLocked">
      <arg type="b" direction="out" name="locked"/>
    </method>
    <signal name="LockedChanged">
      <arg type="b" name="locked"/>
    </signal>
  </interface>
</node>`;

export default class LockStayLitExtension extends Extension {
    enable() {
        this._suppressFade = false;
        this._suppressNextActive = false;
        this._origResetLockScreen = null;
        this._origSetActive = null;
        this._lockedSigId = 0;

        const shield = Main.screenShield;
        if (shield) {
            const ext = this;
            if (typeof shield._resetLockScreen === 'function') {
                this._origResetLockScreen = shield._resetLockScreen;
                shield._resetLockScreen = function (params) {
                    if (ext._suppressFade && params) {
                        params = {...params, fadeToBlack: false};
                    }
                    return ext._origResetLockScreen.call(this, params);
                };
            }
            if (typeof shield._setActive === 'function') {
                this._origSetActive = shield._setActive;
                shield._setActive = function (active) {
                    if (active && ext._suppressNextActive) {
                        ext._suppressNextActive = false;
                        return;
                    }
                    return ext._origSetActive.call(this, active);
                };
            }
            this._lockedSigId = shield.connect('locked-changed', () => {
                const locked = Boolean(shield.locked);
                if (!locked)
                    this._suppressNextActive = false;
                if (this._dbus) {
                    this._dbus.emit_signal(
                        'LockedChanged',
                        new GLib.Variant('(b)', [locked])
                    );
                }
            });
        }

        this._dbus = Gio.DBusExportedObject.wrapJSObject(IFACE_XML, this);
        this._dbus.export(Gio.DBus.session, '/local/TabletPower/Shell');
        this._nameOwnerId = Gio.DBus.own_name(
            Gio.BusType.SESSION,
            'local.TabletPower.Shell',
            Gio.BusNameOwnerFlags.NONE,
            null,
            null,
            null
        );
    }

    disable() {
        const shield = Main.screenShield;
        if (shield) {
            if (this._lockedSigId) {
                shield.disconnect(this._lockedSigId);
                this._lockedSigId = 0;
            }
            if (this._origResetLockScreen) {
                shield._resetLockScreen = this._origResetLockScreen;
                this._origResetLockScreen = null;
            }
            if (this._origSetActive) {
                shield._setActive = this._origSetActive;
                this._origSetActive = null;
            }
        }
        if (this._dbus) {
            this._dbus.unexport();
            this._dbus = null;
        }
        if (this._nameOwnerId) {
            Gio.DBus.unown_name(this._nameOwnerId);
            this._nameOwnerId = 0;
        }
    }

    LockStayLit() {
        const shield = Main.screenShield;
        if (!shield)
            return false;
        this._suppressFade = true;
        this._suppressNextActive = true;
        try {
            shield.lock(true);
        } finally {
            this._suppressFade = false;
        }
        return true;
    }

    MarkScreenSaverActive() {
        const shield = Main.screenShield;
        if (!shield)
            return false;
        this._suppressNextActive = false;
        if (shield.locked && !shield.active && this._origSetActive) {
            this._origSetActive.call(shield, true);
        }
        return true;
    }

    WakeLockScreen() {
        const shield = Main.screenShield;
        if (!shield)
            return false;
        if (shield._fadeTimeoutId) {
            GLib.source_remove(shield._fadeTimeoutId);
            shield._fadeTimeoutId = 0;
        }
        if (shield._longLightbox)
            shield._longLightbox.lightOff();
        if (shield._shortLightbox)
            shield._shortLightbox.lightOff();
        if (shield.active) {
            shield._wakeUpScreen();
        } else {
            shield.emit('wake-up-screen');
        }
        return true;
    }

    IsLocked() {
        return Boolean(Main.screenShield && Main.screenShield.locked);
    }
}
