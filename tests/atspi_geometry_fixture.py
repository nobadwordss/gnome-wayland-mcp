"""A single GTK window with a solid screenshot marker and a real checkbox."""

import sys

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
from gi.repository import Gdk, Gtk


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="AT-SPI geometry")
    window.set_titlebar(Gtk.HeaderBar())
    window.set_default_size(350, 245)
    fixed = Gtk.Fixed()
    styles = Gtk.CssProvider()
    styles.load_from_string(
        ".marker { background: #d84292; border: 0; border-radius: 0; box-shadow: none; }"
    )
    Gtk.StyleContext.add_provider_for_display(
        Gdk.Display.get_default(), styles, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION
    )
    marker = Gtk.Button(label="Pixel marker")
    marker.add_css_class("marker")
    marker.set_size_request(160, 50)
    fixed.put(marker, 60, 70)
    fixed.put(Gtk.CheckButton(label="Check state"), 60, 150)
    window.set_child(fixed)
    if sys.argv[1] == "maximized":
        window.maximize()
    window.present()


app = Gtk.Application(application_id="org.example.AtspiGeometry")
app.connect("activate", activate)
raise SystemExit(app.run([]))
