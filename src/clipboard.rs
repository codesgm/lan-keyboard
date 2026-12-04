//! Clipboard compartilhado: texto, arquivos/pastas e imagens. Uma thread
//! observa o clipboard local e aplica o que vem do outro PC.
//!
//! Detecção de mudança sem ler o conteúdo à toa:
//! - Linux: evento XFixes no CLIPBOARD do XWayland (o GNOME espelha o clipboard
//!   Wayland nele).
//! - Windows: `GetClipboardSequenceNumber`.
//!
//! Prioridade ao ler: arquivos > texto > imagem (copiar arquivos no gerenciador
//! também gera texto com os caminhos; copiar células de planilha gera imagem).

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Maior texto enviado. Acima disso, ignora (evita travar o mouse na rede).
pub const MAX_TEXT: usize = 4 * 1024 * 1024;
/// Maior imagem lida do clipboard (RGBA, 8192×8192).
const MAX_IMAGE_RGBA: usize = 256 << 20;
const POLL: Duration = Duration::from_millis(150);
/// Depois de colocar uma imagem vinda do outro PC, ignora mudanças por um tempo
/// (a releitura pode não bater bit a bit e voltaria para o outro PC).
const IMAGE_ECHO_GUARD: Duration = Duration::from_millis(1500);

/// Copiado neste PC.
pub enum Local {
    Text(String),
    Files(Vec<PathBuf>),
    /// PNG.
    Image(Vec<u8>),
}

/// Vindo do outro PC, para pôr no clipboard local.
pub enum Remote {
    Text(String),
    Files(Vec<PathBuf>),
    Image { w: usize, h: usize, rgba: Vec<u8> },
    /// Windows: arquivos virtuais (o Explorer lê do outro PC ao colar).
    #[cfg(windows)]
    Virtual(crate::vclip_windows::Files),
}

#[derive(Clone)]
pub struct ClipSetter(std_mpsc::Sender<Remote>);

impl ClipSetter {
    #[cfg(test)]
    pub fn test_pair() -> (Self, std_mpsc::Receiver<Remote>) {
        let (tx, rx) = std_mpsc::channel();
        (Self(tx), rx)
    }

    pub fn set(&self, r: Remote) {
        let _ = self.0.send(r);
    }
}

pub struct ClipSync {
    changes: Option<mpsc::UnboundedReceiver<Local>>,
    setter: ClipSetter,
}

impl ClipSync {
    /// `files`: também arquivos e imagens.
    pub fn start(files: bool) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (set_tx, set_rx) = std_mpsc::channel();
        std::thread::spawn(move || {
            if let Err(e) = run(tx, set_rx, files) {
                log::warn!("clipboard desativado: {e:#}");
            }
        });
        Self { changes: Some(rx), setter: ClipSetter(set_tx) }
    }

    pub fn setter(&self) -> ClipSetter {
        self.setter.clone()
    }

    pub fn set(&self, r: Remote) {
        self.setter.set(r);
    }

    /// Próxima cópia local. Fica pendente para sempre se a thread morreu.
    pub async fn next(&mut self) -> Local {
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
pub async fn next(c: &mut Option<ClipSync>) -> Local {
    match c {
        Some(c) => c.next().await,
        None => std::future::pending().await,
    }
}

fn fp<T: Hash>(tag: u8, v: &T) -> u64 {
    let mut h = DefaultHasher::new();
    tag.hash(&mut h);
    v.hash(&mut h);
    h.finish()
}

fn fp_text(s: &str) -> u64 {
    fp(1, &s)
}

fn fp_files(p: &[PathBuf]) -> u64 {
    let mut v: Vec<&PathBuf> = p.iter().collect();
    v.sort();
    fp(2, &v)
}

fn fp_image(w: usize, h: usize, rgba: &[u8]) -> u64 {
    fp(3, &(w, h, rgba))
}

fn run(tx: mpsc::UnboundedSender<Local>, set_rx: std_mpsc::Receiver<Remote>, files: bool) -> anyhow::Result<()> {
    let mut cb = arboard::Clipboard::new()?;
    let mut watch = Watcher::new()?;
    #[cfg(target_os = "linux")]
    let owner = if files {
        match x11owner::Owner::new() {
            Ok(o) => Some(o),
            Err(e) => {
                log::warn!("clipboard: colar arquivos desativado: {e:#}");
                None
            }
        }
    } else {
        None
    };
    // Arquivos que vieram do outro PC (pasta temporária ou pasta virtual).
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut ours: Vec<PathBuf> = crate::xfer::staging_root().into_iter().collect();
    #[cfg(target_os = "linux")]
    ours.extend(crate::vfs::mount_dir());
    let mut last: Option<u64> = None;
    let mut image_guard: Option<Instant> = None;
    #[cfg(windows)]
    let mut vclip: Option<crate::vclip_windows::VClip> = None;
    loop {
        loop {
            match set_rx.try_recv() {
                Ok(Remote::Text(text)) => {
                    last = Some(fp_text(&text));
                    if let Err(e) = cb.set_text(text) {
                        log::warn!("clipboard: falha ao colar texto remoto: {e}");
                    }
                }
                Ok(Remote::Files(paths)) => {
                    last = Some(fp_files(&paths));
                    #[cfg(target_os = "linux")]
                    let r = match &owner {
                        Some(o) => o.own(&paths),
                        None => Err(anyhow::anyhow!("sem XWayland")),
                    };
                    #[cfg(windows)]
                    let r = cb.set().file_list(&paths).map_err(anyhow::Error::from);
                    if let Err(e) = r {
                        log::warn!("clipboard: falha ao colocar arquivos: {e:#}");
                    }
                }
                Ok(Remote::Image { w, h, rgba }) => {
                    last = Some(fp_image(w, h, &rgba));
                    image_guard = Some(Instant::now() + IMAGE_ECHO_GUARD);
                    let img = arboard::ImageData { width: w, height: h, bytes: rgba.into() };
                    if let Err(e) = cb.set_image(img) {
                        log::warn!("clipboard: falha ao colocar imagem: {e}");
                    }
                }
                #[cfg(windows)]
                Ok(Remote::Virtual(files)) => {
                    // Não sai nada em CF_HDROP/texto/imagem: a releitura local não ecoa.
                    last = None;
                    if vclip.is_none() {
                        match crate::vclip_windows::VClip::start() {
                            Ok(v) => vclip = Some(v),
                            Err(e) => log::warn!("clipboard: arquivos virtuais indisponíveis: {e:#}"),
                        }
                    }
                    if let Some(v) = &vclip {
                        v.set(files);
                    }
                }
                Err(std_mpsc::TryRecvError::Empty) => break,
                Err(std_mpsc::TryRecvError::Disconnected) => return Ok(()),
            }
        }
        if watch.changed() {
            let guard = image_guard.is_some_and(|t| Instant::now() < t);
            if let Some(local) = read_local(&mut cb, files, &ours, &mut last, guard) {
                if tx.send(local).is_err() {
                    return Ok(());
                }
            }
        }
        if tx.is_closed() {
            return Ok(());
        }
        std::thread::sleep(POLL);
    }
}

fn read_local(cb: &mut arboard::Clipboard, files: bool, ours: &[PathBuf], last: &mut Option<u64>, image_guard: bool) -> Option<Local> {
    let mut changed = |f: u64| {
        let new = *last != Some(f);
        *last = Some(f);
        new
    };
    if files {
        if let Ok(list) = cb.get().file_list() {
            let list: Vec<PathBuf> = list.into_iter().filter(|p| p.is_absolute()).collect();
            if !list.is_empty() {
                let f = fp_files(&list);
                // Arquivos que nós mesmos recebemos: não devolve ao outro PC.
                if list.iter().all(|p| ours.iter().any(|r| p.starts_with(r))) {
                    *last = Some(f);
                    return None;
                }
                return changed(f).then(|| {
                    log::debug!("clipboard: {} arquivo(s) copiados", list.len());
                    Local::Files(list)
                });
            }
        }
    }
    if let Ok(text) = cb.get_text() {
        if !text.is_empty() {
            if !changed(fp_text(&text)) {
                return None;
            }
            if text.len() > MAX_TEXT {
                log::warn!("clipboard: texto de {} bytes grande demais, não enviado", text.len());
                return None;
            }
            log::debug!("clipboard: enviando {} bytes de texto", text.len());
            return Some(Local::Text(text));
        }
    }
    if files && !image_guard {
        let img = cb.get_image();
        if let Err(e) = &img {
            log::debug!("clipboard: sem imagem: {e}");
        }
        if let Ok(img) = img {
            if img.width.saturating_mul(img.height).saturating_mul(4) > MAX_IMAGE_RGBA {
                log::warn!("clipboard: imagem {}×{} grande demais", img.width, img.height);
                return None;
            }
            if !changed(fp_image(img.width, img.height, &img.bytes)) {
                return None;
            }
            match encode_png(img.width, img.height, &img.bytes) {
                Ok(png) if png.len() as u64 <= crate::xfer::MAX_IMAGE_PNG => return Some(Local::Image(png)),
                Ok(png) => log::warn!("clipboard: imagem de {} grande demais", crate::xfer::human(png.len() as u64)),
                Err(e) => log::warn!("clipboard: falha ao codificar imagem: {e}"),
            }
        }
    }
    None
}

fn encode_png(w: usize, h: usize, rgba: &[u8]) -> anyhow::Result<Vec<u8>> {
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive).write_image(
        rgba,
        w as u32,
        h as u32,
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(out)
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

/// Linux: oferece uma lista de arquivos no CLIPBOARD do XWayland nos formatos
/// que o GNOME Files (Nautilus) e outros apps colam: `x-special/gnome-copied-files`
/// e `text/uri-list` (o arboard só oferece o segundo).
#[cfg(target_os = "linux")]
mod x11owner {
    use anyhow::Context as _;
    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_encode};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use x11rb::connection::{Connection as _, RequestConnection as _};
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{
        Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
        SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent, Window, WindowClass,
    };
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    /// RFC 8089: escapa tudo menos não-reservados e `/`.
    const SET: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~').remove(b'/');

    #[derive(Clone, Copy)]
    struct Atoms {
        clipboard: Atom,
        targets: Atom,
        utf8: Atom,
        text_plain: Atom,
        uri: Atom,
        gnome: Atom,
        wake: Atom,
    }

    struct Data {
        uri: Vec<u8>,
        gnome: Vec<u8>,
        text: Vec<u8>,
    }

    pub struct Owner {
        conn: Arc<RustConnection>,
        win: Window,
        atoms: Atoms,
        data: Arc<Mutex<Option<Data>>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    pub fn uri(p: &std::path::Path) -> String {
        format!("file://{}", percent_encode(p.as_os_str().as_bytes(), SET))
    }

    impl Owner {
        pub fn new() -> anyhow::Result<Self> {
            let (conn, screen) = x11rb::connect(None).context("sem XWayland (DISPLAY)")?;
            let conn = Arc::new(conn);
            let root = conn.setup().roots[screen].root;
            let win = conn.generate_id()?;
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                win,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_ONLY,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new(),
            )?;
            let intern = |n: &[u8]| -> anyhow::Result<Atom> { Ok(conn.intern_atom(false, n)?.reply()?.atom) };
            let atoms = Atoms {
                clipboard: intern(b"CLIPBOARD")?,
                targets: intern(b"TARGETS")?,
                utf8: intern(b"UTF8_STRING")?,
                text_plain: intern(b"text/plain;charset=utf-8")?,
                uri: intern(b"text/uri-list")?,
                gnome: intern(b"x-special/gnome-copied-files")?,
                wake: intern(b"LAN_KEYBOARD_WAKE")?,
            };
            conn.flush()?;
            let data = Arc::new(Mutex::new(None));
            let (c, d) = (conn.clone(), data.clone());
            let thread = std::thread::spawn(move || event_loop(&c, atoms, &d));
            Ok(Self { conn, win, atoms, data, thread: Some(thread) })
        }

        pub fn own(&self, paths: &[PathBuf]) -> anyhow::Result<()> {
            let uris: Vec<String> = paths.iter().map(|p| uri(p)).collect();
            let d = Data {
                uri: format!("{}\r\n", uris.join("\r\n")).into_bytes(),
                gnome: format!("copy\n{}", uris.join("\n")).into_bytes(),
                text: paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("\n").into_bytes(),
            };
            // Sem INCR: cabe num pedido só (só itens de 1º nível, sempre pequeno).
            let max = self.conn.maximum_request_bytes().saturating_sub(1024);
            anyhow::ensure!(d.uri.len().max(d.gnome.len()).max(d.text.len()) < max, "lista de arquivos grande demais");
            *self.data.lock().unwrap() = Some(d);
            self.conn.set_selection_owner(self.win, self.atoms.clipboard, x11rb::CURRENT_TIME)?;
            let owner = self.conn.get_selection_owner(self.atoms.clipboard)?.reply()?.owner;
            anyhow::ensure!(owner == self.win, "não conseguiu assumir o clipboard");
            Ok(())
        }
    }

    impl Drop for Owner {
        fn drop(&mut self) {
            // Acorda a thread (evento p/ a própria janela) e espera ela sair.
            let ev = ClientMessageEvent::new(32, self.win, self.atoms.wake, [0u32; 5]);
            let _ = self.conn.send_event(false, self.win, EventMask::NO_EVENT, ev);
            let _ = self.conn.flush();
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
            let _ = self.conn.destroy_window(self.win);
            let _ = self.conn.flush();
        }
    }

    fn event_loop(conn: &RustConnection, atoms: Atoms, data: &Mutex<Option<Data>>) {
        loop {
            let ev = match conn.wait_for_event() {
                Ok(e) => e,
                Err(e) => return log::warn!("clipboard x11: {e}"),
            };
            match ev {
                Event::SelectionRequest(e) => {
                    if let Err(err) = respond(conn, atoms, data, &e) {
                        log::warn!("clipboard x11: resposta falhou: {err}");
                    }
                }
                Event::SelectionClear(e) if e.selection == atoms.clipboard => {
                    *data.lock().unwrap() = None;
                }
                Event::ClientMessage(e) if e.type_ == atoms.wake => return,
                _ => {}
            }
        }
    }

    fn respond(conn: &RustConnection, a: Atoms, data: &Mutex<Option<Data>>, e: &SelectionRequestEvent) -> anyhow::Result<()> {
        let property = if e.property == x11rb::NONE { e.target } else { e.property };
        let ok = {
            let guard = data.lock().unwrap();
            match guard.as_ref() {
                Some(d) if e.selection == a.clipboard => {
                    let t = e.target;
                    if t == a.targets {
                        conn.change_property32(PropMode::REPLACE, e.requestor, property, AtomEnum::ATOM, &[
                            a.targets, a.gnome, a.uri, a.utf8, a.text_plain,
                        ])?;
                        true
                    } else if t == a.uri {
                        conn.change_property8(PropMode::REPLACE, e.requestor, property, t, &d.uri)?;
                        true
                    } else if t == a.gnome {
                        conn.change_property8(PropMode::REPLACE, e.requestor, property, t, &d.gnome)?;
                        true
                    } else if t == a.utf8 || t == a.text_plain {
                        conn.change_property8(PropMode::REPLACE, e.requestor, property, t, &d.text)?;
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            }
        };
        let reply = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: e.time,
            requestor: e.requestor,
            selection: e.selection,
            target: e.target,
            property: if ok { property } else { x11rb::NONE },
        };
        conn.send_event(false, e.requestor, EventMask::NO_EVENT, reply)?;
        conn.flush()?;
        Ok(())
    }

    #[cfg(test)]
    #[test]
    fn uri_escaping() {
        assert_eq!(uri(std::path::Path::new("/tmp/a b/ç#1.txt")), "file:///tmp/a%20b/%C3%A7%231.txt");
    }
}

/// Testes com o clipboard real do GNOME (app GTK4 Wayland do outro lado).
/// Precisa de sessão gráfica: `cargo test clipboard::gnome -- --ignored --test-threads=1`.
/// Salva e restaura o texto do clipboard do usuário.
#[cfg(all(test, target_os = "linux"))]
mod gnome {
    use super::*;

    fn gtk(args: &[&str], hold: f32) -> (bool, String) {
        let out = std::process::Command::new("python3")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/gtk_clip.py"))
            .args(args)
            .env("GDK_BACKEND", "wayland")
            .env("HOLD", hold.to_string())
            .output()
            .unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Quando o app que copiou fecha, o GNOME guarda uma cópia do texto e assume o
    /// clipboard (persistência). Espera isso passar antes do próximo passo.
    async fn settle(c: &mut ClipSync) {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        while next_within(c, 300).await.is_some() {}
    }

    async fn next_within(c: &mut ClipSync, ms: u64) -> Option<Local> {
        tokio::time::timeout(Duration::from_millis(ms), c.next()).await.ok()
    }

    #[tokio::test]
    #[ignore]
    async fn files_and_images_roundtrip() {
        let _ = env_logger::builder().is_test(true).filter_level(log::LevelFilter::Debug).try_init();
        let (_, saved) = gtk(&["read-text"], 0.0);
        let dir = std::env::temp_dir().join("lankb-clip-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("pasta com espaço")).unwrap();
        let f1 = dir.join("relatório #1.txt");
        std::fs::write(&f1, "oi").unwrap();
        let d1 = dir.join("pasta com espaço");

        let mut c = ClipSync::start(true);
        tokio::time::sleep(Duration::from_millis(400)).await;

        // 1) App copia arquivos (como o GNOME Files) -> ClipSync vê a lista.
        let p1 = f1.to_str().unwrap().to_string();
        let p2 = d1.to_str().unwrap().to_string();
        let writer = std::thread::spawn(move || gtk(&["write-files", &p1, &p2], 3.0));
        match next_within(&mut c, 6000).await {
            Some(Local::Files(mut v)) => {
                v.sort();
                let mut want = vec![f1.clone(), d1.clone()];
                want.sort();
                assert_eq!(v, want);
            }
            Some(Local::Text(t)) => panic!("veio texto em vez de arquivos: {t:?}"),
            Some(Local::Image(_)) => panic!("veio imagem em vez de arquivos"),
            None => panic!("cópia de arquivos não detectada"),
        }
        writer.join().unwrap();
        settle(&mut c).await;

        // 2) Arquivos vindos do outro PC -> app GTK cola a lista certa.
        c.set(Remote::Files(vec![f1.clone(), d1.clone()]));
        tokio::time::sleep(Duration::from_millis(500)).await;
        let (ok, got) = gtk(&["read-files"], 0.0);
        assert!(ok, "GTK não leu arquivos: {got}");
        let mut lines: Vec<&str> = got.lines().collect();
        lines.sort();
        let mut want = vec![f1.to_str().unwrap(), d1.to_str().unwrap()];
        want.sort();
        assert_eq!(lines, want);
        // Formato que o GNOME Files usa para colar.
        let (ok, gnome) = gtk(&["read-mime", "x-special/gnome-copied-files"], 0.0);
        assert!(ok, "sem x-special/gnome-copied-files: {gnome}");
        assert!(gnome.starts_with("copy\nfile://"), "{gnome:?}");
        assert!(gnome.contains("relat%C3%B3rio%20%231.txt"), "{gnome:?}");
        // Não ecoa o que acabou de receber.
        assert!(next_within(&mut c, 800).await.is_none(), "eco de arquivos");

        // 3) App copia imagem (print) -> ClipSync manda PNG.
        let png_path = dir.join("img.png");
        image::RgbaImage::from_fn(64, 48, |x, y| image::Rgba([x as u8 * 4, y as u8 * 5, 128, 255])).save(&png_path).unwrap();
        let pp = png_path.to_str().unwrap().to_string();
        // GTK3 (o GdkTexture do GTK4 não sai pelo PyGObject).
        let writer = std::thread::spawn(move || {
            let st = std::process::Command::new("python3")
                .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/gtk3_copy_image.py"))
                .arg(&pp)
                .env("GDK_BACKEND", "wayland")
                .status()
                .unwrap();
            assert!(st.success());
        });
        match next_within(&mut c, 6000).await {
            Some(Local::Image(png)) => {
                let img = image::load_from_memory(&png).unwrap();
                assert_eq!((img.width(), img.height()), (64, 48));
            }
            _ => panic!("cópia de imagem não detectada"),
        }
        writer.join().unwrap();
        settle(&mut c).await;

        // 4) Imagem vinda do outro PC -> app GTK cola.
        let rgba = vec![200u8; 30 * 20 * 4];
        c.set(Remote::Image { w: 30, h: 20, rgba });
        tokio::time::sleep(Duration::from_millis(600)).await;
        let (ok, dims) = gtk(&["read-image"], 0.0);
        assert!(ok && dims == "30x20", "GTK leu {dims:?}");
        assert!(next_within(&mut c, 800).await.is_none(), "eco de imagem");

        // 5) Texto continua funcionando e tem prioridade sobre imagem.
        let writer = std::thread::spawn(|| gtk(&["write-text", "texto de teste"], 3.0));
        match next_within(&mut c, 6000).await {
            Some(Local::Text(t)) => assert_eq!(t, "texto de teste"),
            _ => panic!("texto não detectado"),
        }
        writer.join().unwrap();

        // Restaura o texto do usuário.
        c.set(Remote::Text(saved));
        tokio::time::sleep(Duration::from_millis(400)).await;
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
