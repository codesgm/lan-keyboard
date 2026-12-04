"""Helper de teste: lê/escreve o clipboard como um app Wayland de verdade (GTK4).
uso: gtk_clip.py read-files | read-mime MIME | read-image | write-files PATH... | write-image PNG | read-text | write-text TXT
"""
import sys, gi
gi.require_version('Gtk', '4.0')
from gi.repository import Gtk, Gdk, Gio, GLib

cmd, args = sys.argv[1], sys.argv[2:]
app = Gtk.Application(application_id=None)
result = {}

def done(code=0):
    result['code'] = code
    app.quit()

def on_activate(app):
    win = Gtk.ApplicationWindow(application=app)
    win.set_default_size(60, 40)
    win.present()
    cb = win.get_display().get_clipboard()

    def guarded():
        try:
            return go()
        except Exception as e:
            print('ERR', e, flush=True); done(1); return False

    # Nunca fica pendurado.
    GLib.timeout_add(15000, lambda: (print('ERR timeout', flush=True), done(3)) and False)

    def go():
        if cmd == 'read-files':
            def cb_done(c, res):
                try:
                    v = c.read_value_finish(res)
                    for f in v.get_files():
                        print(f.get_path(), flush=True)
                    done(0)
                except Exception as e:
                    print('ERR', e, flush=True); done(1)
            cb.read_value_async(Gdk.FileList, 0, None, cb_done)
        elif cmd == 'read-mime':
            def cb_done(c, res):
                try:
                    stream, mime = c.read_finish(res)
                    data = stream.read_bytes(1 << 20, None).get_data()
                    sys.stdout.write(data.decode()); sys.stdout.flush(); done(0)
                except Exception as e:
                    print('ERR', e, flush=True); done(1)
            cb.read_async([args[0]], 0, None, cb_done)
        elif cmd == 'read-text':
            def cb_done(c, res):
                try:
                    print(c.read_text_finish(res), flush=True); done(0)
                except Exception as e:
                    print('ERR', e, flush=True); done(1)
            cb.read_text_async(None, cb_done)
        elif cmd == 'read-image':
            def cb_done(c, res):
                try:
                    t = c.read_texture_finish(res)
                    print(f'{t.get_width()}x{t.get_height()}', flush=True); done(0)
                except Exception as e:
                    print('ERR', e, flush=True); done(1)
            cb.read_texture_async(None, cb_done)
        elif cmd == 'write-files':
            fl = Gdk.FileList.new_from_list([Gio.File.new_for_path(p) for p in args])
            cb.set_content(Gdk.ContentProvider.new_for_value(fl))
            GLib.timeout_add(int(float(GLib.getenv('HOLD') or '3') * 1000), done)
        elif cmd == 'write-image':
            cb.set_content(Gdk.ContentProvider.new_for_value(Gdk.Texture.new_from_filename(args[0])))
            GLib.timeout_add(int(float(GLib.getenv('HOLD') or '3') * 1000), done)
        elif cmd == 'write-text':
            cb.set(args[0])
            GLib.timeout_add(int(float(GLib.getenv('HOLD') or '3') * 1000), done)
        return False
    GLib.timeout_add(700, guarded)

app.connect('activate', on_activate)
app.run([])
sys.exit(result.get('code', 2))
