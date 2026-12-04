"""Helper de teste: copia uma imagem como um app GTK3 (Wayland). uso: gtk3_copy_image.py PNG"""
import gi, sys
gi.require_version('Gtk','3.0'); gi.require_version('GdkPixbuf','2.0')
from gi.repository import Gtk, GLib, GdkPixbuf, Gdk
w = Gtk.Window(); w.show(); w.present()
def go():
    pb = GdkPixbuf.Pixbuf.new_from_file(sys.argv[1])
    Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD).set_image(pb)
    GLib.timeout_add(3000, Gtk.main_quit)
GLib.timeout_add(500, go)
Gtk.main()
