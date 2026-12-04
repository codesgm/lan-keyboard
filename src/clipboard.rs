//! Clipboard compartilhado (texto). Uma thread observa o clipboard local e
//! aplica o que vem do outro PC.
//!
//! Detecção de mudança sem ler o conteúdo à toa:
//! - Linux: evento XFixes no CLIPBOARD do XWayland (o GNOME espelha o clipboard
//!   Wayland nele).
//! - Windows: `GetClipboardSequenceNumber`.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::mpsc as std_mpsc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Maior texto enviado. Acima disso, ignora (evita travar o mouse na rede).
pub const MAX_TEXT: usize = 4 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(150);

pub struct ClipSync {
    changes: Option<mpsc::UnboundedReceiver<String>>,
    set: std_mpsc::Sender<String>,
}

impl ClipSync {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (set_tx, set_rx) = std_mpsc::channel();
        std::thread::spawn(move || {
            if let Err(e) = run(tx, set_rx) {
                log::warn!("clipboard desativado: {e:#}");
            }
        });
        Self { changes: Some(rx), set: set_tx }
    }

    /// Texto vindo do outro PC.
    pub fn set(&self, text: String) {
        let _ = self.set.send(text);
    }

    /// Próximo texto copiado localmente. Fica pendente para sempre se a thread morreu.
    pub async fn next(&mut self) -> String {
        if let Some(rx) = self.changes.as_mut() {
            if let Some(t) = rx.recv().await {
                return t;
            }
            self.changes = None;
        }
        std::future::pending().await
    }
}

/// Para `Option<ClipSync>` dentro de `select!`.
pub async fn next(c: &mut Option<ClipSync>) -> String {
    match c {
        Some(c) => c.next().await,
        None => std::future::pending().await,
    }
}

fn hash(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn run(tx: mpsc::UnboundedSender<String>, set_rx: std_mpsc::Receiver<String>) -> anyhow::Result<()> {
    let mut cb = arboard::Clipboard::new()?;
    let mut watch = Watcher::new()?;
    // Não envia o que já estava copiado antes de conectar.
    let mut last = cb.get_text().ok().map(|t| hash(&t));
    loop {
        loop {
            match set_rx.try_recv() {
                Ok(text) => {
                    last = Some(hash(&text));
                    if let Err(e) = cb.set_text(text) {
                        log::warn!("clipboard: falha ao colar texto remoto: {e}");
                    }
                }
                Err(std_mpsc::TryRecvError::Empty) => break,
                Err(std_mpsc::TryRecvError::Disconnected) => return Ok(()),
            }
        }
        if watch.changed() {
            if let Ok(text) = cb.get_text() {
                let h = hash(&text);
                if Some(h) != last && !text.is_empty() {
                    last = Some(h);
                    if text.len() > MAX_TEXT {
                        log::warn!("clipboard: texto de {} bytes grande demais, não enviado", text.len());
                    } else {
                        log::debug!("clipboard: enviando {} bytes", text.len());
                        if tx.send(text).is_err() {
                            return Ok(());
                        }
                    }
                }
            }
        }
        if tx.is_closed() {
            return Ok(());
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(target_os = "linux")]
struct Watcher {
    conn: x11rb::rust_connection::RustConnection,
}

#[cfg(target_os = "linux")]
impl Watcher {
    fn new() -> anyhow::Result<Self> {
        use anyhow::Context as _;
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
        use x11rb::protocol::xproto::ConnectionExt as _;
        let (conn, screen) = x11rb::connect(None).context("sem XWayland (DISPLAY)")?;
        let root = conn.setup().roots[screen].root;
        conn.xfixes_query_version(5, 0)?.reply()?;
        let atom = conn.intern_atom(false, b"CLIPBOARD")?.reply()?.atom;
        conn.xfixes_select_selection_input(
            root,
            atom,
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE,
        )?;
        conn.flush()?;
        Ok(Self { conn })
    }

    fn changed(&mut self) -> bool {
        use x11rb::connection::Connection as _;
        let mut changed = false;
        while let Ok(Some(ev)) = self.conn.poll_for_event() {
            if matches!(ev, x11rb::protocol::Event::XfixesSelectionNotify(_)) {
                changed = true;
            }
        }
        changed
    }
}

#[cfg(windows)]
struct Watcher {
    seq: u32,
}

#[cfg(windows)]
impl Watcher {
    fn new() -> anyhow::Result<Self> {
        Ok(Self { seq: Self::seq() })
    }

    fn seq() -> u32 {
        unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() }
    }

    fn changed(&mut self) -> bool {
        let s = Self::seq();
        let changed = s != self.seq;
        self.seq = s;
        changed
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// Precisa de sessão GNOME. `cargo test clipboard -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn wayland_roundtrip() {
        let mut c = ClipSync::start();
        tokio::time::sleep(Duration::from_millis(500)).await;
        // Cópia "real" de app Wayland (GTK).
        let script = r#"
import gi, sys
gi.require_version('Gtk','3.0')
from gi.repository import Gtk, GLib
w = Gtk.Window(); w.show()
def go():
    Gtk.Clipboard.get_default(w.get_display()).set_text(sys.argv[1], -1)
    GLib.timeout_add(3000, Gtk.main_quit)
GLib.timeout_add(300, go)
Gtk.main()
"#;
        let mut child = std::process::Command::new("python3")
            .args(["-c", script, "copiado-no-wayland"])
            .env("GDK_BACKEND", "wayland")
            .spawn()
            .unwrap();
        let got = tokio::time::timeout(Duration::from_secs(3), c.next()).await;
        assert_eq!(got.ok().as_deref(), Some("copiado-no-wayland"));
        let _ = child.wait();

        // Remoto -> local: app Wayland precisa enxergar.
        c.set("veio-do-windows".into());
        tokio::time::sleep(Duration::from_millis(600)).await;
        // Wayland só entrega o clipboard p/ janela com foco.
        let read = r#"
import gi
gi.require_version('Gtk','3.0')
from gi.repository import Gtk, GLib
w = Gtk.Window(); w.show(); w.present()
def go():
    print(Gtk.Clipboard.get_default(w.get_display()).wait_for_text(), flush=True)
    Gtk.main_quit()
GLib.timeout_add(800, go)
Gtk.main()
"#;
        let out = std::process::Command::new("python3").args(["-c", read]).env("GDK_BACKEND", "wayland").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "veio-do-windows");
        // Não ecoa o que acabou de receber.
        assert!(tokio::time::timeout(Duration::from_millis(800), c.next()).await.is_err());
    }
}
