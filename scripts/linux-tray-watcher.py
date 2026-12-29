#!/usr/bin/env python3
"""The desktop's side of the tray for scripts/linux-smoke.sh: takes blinker's
icon in (StatusNotifierWatcher), writes down its title, picture and menu, and
when `press` appears in the folder clicks the menu row whose label is in it.
    linux-tray-watcher.py <folder>"""
import os, sys
import dbus, dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

out = sys.argv[1]
DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
ME = "org.kde.StatusNotifierWatcher"
item = {}


def menu():
    p = bus.get_object(item["bus"], item["path"])
    props = dbus.Interface(p, "org.freedesktop.DBus.Properties")
    path = props.Get("org.kde.StatusNotifierItem", "Menu")
    return props, dbus.Interface(bus.get_object(item["bus"], path), "com.canonical.dbusmenu")


def rows():
    _, m = menu()
    m.AboutToShow(0)
    _, (_, _, children) = m.GetLayout(0, -1, dbus.Array([], signature="s"))
    return [(int(i), str(p.get("label", "---")), "+".join(sum([list(map(str, s)) for s in p.get("shortcut", [])], []))) for i, p, _ in children]


def describe():
    props, _ = menu()
    get = lambda k: props.Get("org.kde.StatusNotifierItem", k)
    with open(out + "/tray-menu.txt", "w") as f:
        f.write(f"title: {get('Title')}\n")
        for w, h, data in get("IconPixmap"):
            f.write(f"icon: {w}x{h}\n")
            b = bytes(data)
            assert len(b) == w * h * 4
            with open(f"{out}/tray-icon-{w}.pam", "wb") as i:
                i.write(f"P7\nWIDTH {w}\nHEIGHT {h}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n".encode())
                i.write(b"".join(bytes((b[k + 1], b[k + 2], b[k + 3], b[k])) for k in range(0, len(b), 4)))
        for _, label, keys in rows():
            f.write(f"{label}  [{keys}]\n")
    return False


def look():
    p = out + "/press"
    if os.path.exists(p) and item:
        want = open(p).read().strip()
        os.remove(p)
        for i, label, _ in rows():
            if want in label:
                menu()[1].Event(i, "clicked", dbus.String("", variant_level=1), dbus.UInt32(0))
                print("clicked", label, flush=True)
    return True


class Watcher(dbus.service.Object):
    @dbus.service.method(ME, in_signature="s", sender_keyword="sender")
    def RegisterStatusNotifierItem(self, service, sender=None):
        print("item", service, sender, flush=True)
        item["path"] = service if service.startswith("/") else "/StatusNotifierItem"
        item["bus"] = sender
        GLib.timeout_add(700, describe)

    @dbus.service.method(ME, in_signature="s")
    def RegisterStatusNotifierHost(self, service):
        pass

    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="ss", out_signature="v")
    def Get(self, interface, name):
        return {"IsStatusNotifierHostRegistered": True, "ProtocolVersion": dbus.Int32(0)}.get(str(name), dbus.Array([], signature="s"))

    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        return {"IsStatusNotifierHostRegistered": True, "ProtocolVersion": dbus.Int32(0), "RegisteredStatusNotifierItems": dbus.Array([], signature="s")}


name = dbus.service.BusName(ME, bus)
Watcher(name, "/StatusNotifierWatcher")
GLib.timeout_add(200, look)
GLib.MainLoop().run()
