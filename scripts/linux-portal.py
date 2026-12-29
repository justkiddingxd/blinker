#!/usr/bin/env python3
"""A stand-in for the desktop portal's global shortcuts, as strict as
xdg-desktop-portal 1.21: only for a program that has registered itself with a
name that has a desktop entry. Prints what it is asked.
  linux-portal.py            runs it
  linux-portal.py press ID   the shortcut ID is pressed"""
import os
import sys

import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

NAME, PATH = "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop"
SHORTCUTS, TEST = "org.freedesktop.portal.GlobalShortcuts", "blinker.Test"


class NotAllowed(dbus.DBusException):
    _dbus_error_name = "org.freedesktop.portal.Error.NotAllowed"


class Request(dbus.service.Object):
    @dbus.service.signal("org.freedesktop.portal.Request", signature="ua{sv}")
    def Response(self, code, results):
        pass


class Portal(dbus.service.Object):
    def __init__(self, bus):
        super().__init__(dbus.service.BusName(NAME, bus), PATH)
        self.bus, self.known, self.requests, self.session = bus, {}, {}, None

    def answer(self, sender, options, results):
        who = sender[1:].replace(".", "_")
        path = f"{PATH}/request/{who}/{options['handle_token']}"
        self.requests[path] = r = Request(self.bus, path)
        GLib.timeout_add(50, lambda: r.Response(0, dbus.Dictionary(results, signature="sv")))
        return dbus.ObjectPath(path)

    @dbus.service.method("org.freedesktop.host.portal.Registry", "sa{sv}", "", sender_keyword="sender")
    def Register(self, app, options, sender=None):
        entry = os.path.join(os.environ["XDG_DATA_HOME"], "applications", f"{app}.desktop")
        if not os.path.exists(entry):
            raise NotAllowed(f"App info not found for '{app}'")
        self.known[sender] = str(app)
        print("registered", app, flush=True)

    @dbus.service.method(SHORTCUTS, "a{sv}", "o", sender_keyword="sender")
    def CreateSession(self, options, sender=None):
        if sender not in self.known:
            print("refused: no app id", flush=True)
            raise NotAllowed("An app id is required")
        self.session = f"{PATH}/session/{sender[1:].replace('.', '_')}/{options['session_handle_token']}"
        return self.answer(sender, options, {"session_handle": self.session})

    @dbus.service.method(SHORTCUTS, "oa(sa{sv})sa{sv}", "o", sender_keyword="sender")
    def BindShortcuts(self, session, shortcuts, parent, options, sender=None):
        given = []
        for name, what in shortcuts:
            print("asked for", name, what["preferred_trigger"], flush=True)
            # "last" stays without a key
            given.append((name, {"description": what["description"], "trigger_description": "" if name == "last" else what["preferred_trigger"]}))
        return self.answer(sender, options, {"shortcuts": dbus.Array(given, signature="(sa{sv})")})

    @dbus.service.signal(SHORTCUTS, signature="osta{sv}")
    def Activated(self, session, name, time, options):
        pass

    @dbus.service.method(TEST, "s", "")
    def Press(self, name):
        self.Activated(dbus.ObjectPath(self.session), name, dbus.UInt64(1), dbus.Dictionary({}, signature="sv"))


dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
if sys.argv[1:2] == ["press"]:
    dbus.Interface(bus.get_object(NAME, PATH), TEST).Press(sys.argv[2])
else:
    portal = Portal(bus)
    print("ready", flush=True)
    GLib.MainLoop().run()
