//! Servidor genérico: rede + troca de tela. Captura vem de um backend por SO
//! (`capture_linux` / `capture_windows`) via canais.

use crate::config::{Config, Side};
use crate::protocol::{Msg, PROTOCOL_VERSION};
use crate::secure::{self, Sealer};
use crate::switch::Layout;
use crate::worker::Shared;
use anyhow::Context as _;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

/// Área total do desktop local (bounding box dos monitores).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Desktop {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Desktop {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn bounding_box(regions: impl Iterator<Item = (i32, i32, i32, i32)>) -> Option<Desktop> {
        let mut b: Option<(i32, i32, i32, i32)> = None;
        for (x, y, w, h) in regions {
            b = Some(match b {
                None => (x, y, x + w, y + h),
                Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x + w), y1.max(y + h)),
            });
        }
        b.map(|(x0, y0, x1, y1)| Desktop { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
    }

    /// Posição do cursor ao longo da borda, relativa ao desktop.
    pub fn along_edge(&self, side: Side, x: f32, y: f32) -> f32 {
        match side {
            Side::Top | Side::Bottom => x - self.x as f32,
            Side::Left | Side::Right => y - self.y as f32,
        }
    }

    /// Onde pôr o cursor local ao voltar: alguns px p/ dentro da borda.
    pub fn return_cursor(&self, side: Side, along: f32) -> (f64, f64) {
        let along = along as f64;
        let (x, y, w, h) = (self.x as f64, self.y as f64, self.w as f64, self.h as f64);
        match side {
            Side::Top => (x + along, y + 4.0),
            Side::Bottom => (x + along, y + h - 5.0),
            Side::Left => (x + 4.0, y + along),
            Side::Right => (x + w - 5.0, y + along),
        }
    }
}

/// Intervalo de envio de movimento (~60 Hz, refresh típico de monitor).
const MOVE_FLUSH: Duration = Duration::from_millis(16);

pub enum CapEvent {
    /// Cursor bateu na borda; captura ativa. `along` = posição na borda (px).
    Activated { along: f32 },
    Input(Msg),
    /// Captura terminou sem pedido (atalho de emergência ou SO).
    Released,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Failed(String),
}

pub enum CapCmd {
    /// Termina a captura e põe cursor local em `along` na borda.
    Release { along: f32 },
}

pub struct CaptureHandle {
    pub desktop: Desktop,
    pub events: mpsc::UnboundedReceiver<CapEvent>,
    pub cmds: mpsc::UnboundedSender<CapCmd>,
    /// Thread de captura; o Drop espera ela encerrar a sessão no SO.
    pub thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        // Fecha o canal de comandos -> thread solta a captura e encerra.
        self.cmds = mpsc::unbounded_channel().0;
        if let Some(t) = self.thread.take() {
            let deadline = Instant::now() + Duration::from_secs(4);
            while !t.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if t.is_finished() {
                let _ = t.join();
            } else {
                log::warn!("captura não encerrou em 4s");
            }
        }
    }
}

#[cfg(target_os = "linux")]
async fn start_capture(side: Side) -> anyhow::Result<CaptureHandle> {
    crate::capture_linux::start(side).await
}

#[cfg(windows)]
async fn start_capture(side: Side) -> anyhow::Result<CaptureHandle> {
    crate::capture_windows::start(side)
}

enum ClientEvent {
    Connected { id: u64, writer: OwnedWriteHalf, sealer: Sealer, screen: (u32, u32), host: String, monitors: Vec<crate::monitors::Monitor> },
    Msg { id: u64, msg: Msg },
    Gone { id: u64 },
}

struct Client {
    id: u64,
    writer: OwnedWriteHalf,
    sealer: Sealer,
    screen: (u32, u32),
}

impl Client {
    async fn send(&mut self, msg: &Msg) -> anyhow::Result<()> {
        let frame = self.sealer.seal(msg)?;
        self.writer.write_all(&frame).await?;
        Ok(())
    }
}

/// Anti força bruta: máx. 5 handshakes falhos por minuto.
#[derive(Default)]
struct Limiter {
    fails: VecDeque<Instant>,
}

const MAX_FAILS: usize = 5;
const FAIL_WINDOW: Duration = Duration::from_secs(60);

impl Limiter {
    fn prune(&mut self) {
        while self.fails.front().is_some_and(|t| t.elapsed() > FAIL_WINDOW) {
            self.fails.pop_front();
        }
    }
    fn blocked(&mut self) -> bool {
        self.prune();
        self.fails.len() >= MAX_FAILS
    }
    fn fail(&mut self) {
        self.fails.push_back(Instant::now());
    }
}

pub async fn run(cfg: Config, shared: Shared) -> anyhow::Result<()> {
    secure::check_pin(&cfg.pin)?;
    let listener = TcpListener::bind(("0.0.0.0", cfg.port))
        .await
        .with_context(|| format!("porta {} ocupada?", cfg.port))?;

    shared.status("Iniciando captura…");
    let mut capture = start_capture(cfg.remote_side).await?;
    let desktop = capture.desktop;
    let cmds = capture.cmds.clone();
    shared.update(|s| s.local_size = Some((desktop.w as u32, desktop.h as u32)));
    log::info!("desktop local {desktop:?}");

    let (ctx_tx, mut ctx_rx) = mpsc::channel::<ClientEvent>(256);
    let mut next_id = 0u64;
    let mut client: Option<Client> = None;
    // Some(along na entrada) = captura ativa e cliente controlando.
    let mut captured: Option<f32> = None;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(1));
    // Mouse de 1000 Hz -> 1000 eventos/s no compositor do outro lado (GNOME chega a 50% CPU).
    // Soma os movimentos e envia 1 por quadro (~60 Hz).
    let mut pending_move = (0.0f32, 0.0f32);
    let mut move_tick = tokio::time::interval(MOVE_FLUSH);
    move_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let awake = crate::awake::Awake::start();
    let mut clip = cfg.share_clipboard.then(|| crate::clipboard::ClipSync::start(cfg.share_files));
    let (xfer, mut xfer_out) = crate::xfer::Xfer::start(
        crate::xfer::Role::Server,
        crate::xfer::Settings::from_config(&cfg),
        shared.clone(),
        clip.as_ref().map(|c| c.setter()),
        crate::xfer::staging_root(),
        crate::xfer::vfs_dir(),
    );
    let mut awake_tick = tokio::time::interval(crate::awake::REPORT_EVERY);
    let limiter = Arc::new(Mutex::new(Limiter::default()));
    let hello = Msg::Hello {
        version: PROTOCOL_VERSION,
        host: hostname(),
        screen: (desktop.w as u32, desktop.h as u32),
        monitors: crate::monitors::detect(),
    };
    let release = |along: f32| {
        let _ = cmds.send(CapCmd::Release { along });
    };
    let layout = |c: &Client| Layout {
        side: cfg.remote_side,
        offset: cfg.remote_offset,
        local: (desktop.w as f32, desktop.h as f32),
        remote: (c.screen.0 as f32, c.screen.1 as f32),
    };

    shared.status(format!("Aguardando cliente na porta {}…", cfg.port));
    let mut here_sent = None;
    loop {
        // Arquivos copiados no cliente só são baixados quando o cursor volta para cá.
        if here_sent != Some(captured.is_none()) {
            here_sent = Some(captured.is_none());
            xfer.set_here(captured.is_none());
        }
        tokio::select! {
            acc = listener.accept() => {
                let (sock, addr) = acc?;
                if limiter.lock().unwrap().blocked() {
                    log::warn!("recusando {addr}: muitas tentativas de PIN erradas, aguarde 1 min");
                    shared.status("Muitas tentativas de PIN erradas. Bloqueado por 1 min.");
                    continue;
                }
                next_id += 1;
                log::info!("conexão de {addr}");
                tokio::spawn(handle_client(next_id, sock, ctx_tx.clone(), cfg.pin.clone(), hello.clone(), limiter.clone(), xfer.clone()));
            }
            Some(ev) = ctx_rx.recv() => match ev {
                ClientEvent::Connected { id, writer, sealer, screen, host, monitors } => {
                    if let Some(along) = captured.take() {
                        release(along);
                    }
                    shared.update(|s| { s.remote_size = Some(screen); s.remote_monitors = Some(monitors); s.peer = Some(host.clone()); });
                    shared.status(format!("Conectado: {host} ({}x{})", screen.0, screen.1));
                    xfer.peer_gone();
                    client = Some(Client { id, writer, sealer, screen });
                }
                ClientEvent::Msg { id, msg: Msg::Leave { pos, .. } } if client.as_ref().is_some_and(|c| c.id == id) => {
                    log::info!("cliente saiu pela borda em {pos}");
                    if captured.take().is_some() {
                        release(layout(client.as_ref().unwrap()).remote_to_local(pos));
                    }
                }
                ClientEvent::Msg { id, msg: Msg::Clipboard { text } } if client.as_ref().is_some_and(|c| c.id == id) => {
                    xfer.remote_text();
                    if let Some(c) = &clip {
                        c.set(crate::clipboard::Remote::Text(text));
                    }
                }
                ClientEvent::Msg { id, msg: m @ (Msg::ClipOffer(_) | Msg::ClipPull { .. }) } if client.as_ref().is_some_and(|c| c.id == id) => {
                    xfer.peer(m);
                }
                ClientEvent::Msg { id, msg: Msg::Awake } if client.as_ref().is_some_and(|c| c.id == id) => {
                    if cfg.keep_awake {
                        awake.poke();
                    }
                }
                ClientEvent::Gone { id } if client.as_ref().is_some_and(|c| c.id == id) => {
                    client = None;
                    xfer.peer_gone();
                    if let Some(along) = captured.take() {
                        release(along);
                    }
                    shared.update(|s| s.peer = None);
                    shared.status(format!("Cliente desconectou. Aguardando na porta {}…", cfg.port));
                }
                _ => {}
            },
            ev = capture.events.recv() => match ev {
                None => anyhow::bail!("captura encerrou"),
                Some(CapEvent::Failed(e)) => anyhow::bail!("captura: {e}"),
                Some(CapEvent::Activated { along }) => {
                    log::info!("captura ativada em {along}");
                    pending_move = (0.0, 0.0);
                    match client.as_mut() {
                        Some(c) => {
                            let pos = layout(c).local_to_remote(along);
                            if c.send(&Msg::Enter { edge: cfg.remote_side.opposite(), pos }).await.is_ok() {
                                captured = Some(along);
                            } else {
                                release(along);
                            }
                        }
                        None => release(along),
                    }
                }
                Some(CapEvent::Released) => {
                    log::info!("captura liberada localmente");
                    if captured.take().is_some() {
                        if let Some(c) = client.as_mut() {
                            let _ = c.send(&Msg::ReleaseAll).await;
                        }
                    }
                }
                Some(CapEvent::Input(Msg::MouseMove { dx, dy })) => {
                    if captured.is_some() {
                        pending_move.0 += dx;
                        pending_move.1 += dy;
                    }
                }
                Some(CapEvent::Input(msg)) => {
                    if let (Some(along), Some(c)) = (captured, client.as_mut()) {
                        // Movimento pendente antes de clique/tecla, p/ manter a ordem.
                        let mv = std::mem::take(&mut pending_move);
                        let mut ok = mv == (0.0, 0.0) || c.send(&Msg::MouseMove { dx: mv.0, dy: mv.1 }).await.is_ok();
                        ok = ok && c.send(&msg).await.is_ok();
                        if !ok {
                            captured = None;
                            release(along);
                        }
                    }
                }
            },
            _ = move_tick.tick() => {
                let mv = std::mem::take(&mut pending_move);
                if mv != (0.0, 0.0) {
                    if let (Some(along), Some(c)) = (captured, client.as_mut()) {
                        if c.send(&Msg::MouseMove { dx: mv.0, dy: mv.1 }).await.is_err() {
                            captured = None;
                            release(along);
                        }
                    }
                }
            }
            local = crate::clipboard::next(&mut clip) => match local {
                crate::clipboard::Local::Text(text) => {
                    xfer.local_text();
                    if let Some(c) = client.as_mut() {
                        let _ = c.send(&Msg::Clipboard { text }).await;
                    }
                }
                crate::clipboard::Local::Files(p) => xfer.local(crate::xfer::Content::Files(p)),
                crate::clipboard::Local::Image(png) => xfer.local(crate::xfer::Content::Image(png)),
            },
            Some(m) = xfer_out.recv() => {
                if let Some(c) = client.as_mut() {
                    let _ = c.send(&m).await;
                }
            }
            _ = heartbeat.tick() => {
                if let Some(c) = client.as_mut() {
                    let _ = c.send(&Msg::Heartbeat).await;
                }
            }
            _ = awake_tick.tick() => {
                if let Some(c) = client.as_mut() {
                    if cfg.keep_awake && awake.user_active() {
                        let _ = c.send(&Msg::Awake).await;
                    }
                }
            }
        }
    }
}

enum First {
    Control { sealer: Sealer, opener: secure::Opener, host: String, screen: (u32, u32), monitors: Vec<crate::monitors::Monitor> },
    Data { sealer: Sealer, opener: secure::Opener, id: u64, push: bool, random: bool },
}

async fn handle_client(
    id: u64,
    sock: TcpStream,
    tx: mpsc::Sender<ClientEvent>,
    pin: String,
    hello: Msg,
    limiter: Arc<Mutex<Limiter>>,
    xfer: crate::xfer::Xfer,
) {
    let _ = sock.set_nodelay(true);
    let (mut reader, mut writer) = sock.into_split();
    // Handshake + Hellos em até 5s; qualquer falha conta como tentativa de PIN.
    let auth = async {
        let (mut sealer, mut opener) = secure::handshake(&mut reader, &mut writer, &pin, true).await?;
        let frame = sealer.seal(&hello)?;
        writer.write_all(&frame).await?;
        match opener.read(&mut reader).await? {
            Msg::Hello { version, host, screen, monitors } if version == PROTOCOL_VERSION => {
                Ok(First::Control { sealer, opener, host, screen, monitors })
            }
            Msg::DataHello { version, id, push, random } if version == PROTOCOL_VERSION => {
                Ok(First::Data { sealer, opener, id, push, random })
            }
            Msg::Hello { version, .. } | Msg::DataHello { version, .. } => {
                anyhow::bail!("versão do cliente {version} ≠ {PROTOCOL_VERSION}")
            }
            other => anyhow::bail!("esperava Hello, veio {other:?}"),
        }
    };
    let first = match tokio::time::timeout(Duration::from_secs(5), auth).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            log::warn!("cliente {id} recusado: {e:#}");
            limiter.lock().unwrap().fail();
            return;
        }
        Err(_) => {
            log::warn!("cliente {id} recusado: timeout no handshake");
            limiter.lock().unwrap().fail();
            return;
        }
    };
    let (sealer, mut opener, host, screen, monitors) = match first {
        First::Control { sealer, opener, host, screen, monitors } => (sealer, opener, host, screen, monitors),
        First::Data { sealer, opener, id: offer, push, random } => {
            log::info!("conexão de dados {id} (oferta {offer:016x}, {})", if push { "recebendo" } else { "enviando" });
            xfer.data(offer, push, random, crate::xfer::DataConn { reader, writer, sealer, opener });
            return;
        }
    };
    if tx.send(ClientEvent::Connected { id, writer, sealer, screen, host, monitors }).await.is_err() {
        return;
    }
    loop {
        match tokio::time::timeout(Duration::from_secs(4), opener.read(&mut reader)).await {
            Ok(Ok(msg)) => {
                if tx.send(ClientEvent::Msg { id, msg }).await.is_err() {
                    return;
                }
            }
            Ok(Err(e)) => {
                log::info!("cliente {id} saiu: {e}");
                break;
            }
            Err(_) => {
                log::warn!("cliente {id} sem heartbeat");
                break;
            }
        }
    }
    let _ = tx.send(ClientEvent::Gone { id }).await;
}

pub fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_string()))
        .unwrap_or_else(|| "pc".into())
}

/// Detecta Ctrl+Alt+Pause. Recebe códigos evdev (Linux) ou VK (Windows) já classificados.
#[derive(Default)]
pub struct Hotkey {
    ctrl: u8,
    alt: u8,
}

pub enum KeyKind {
    Ctrl,
    Alt,
    Pause,
    Other,
}

impl Hotkey {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Retorna true quando Ctrl+Alt+Pause é pressionado.
    pub fn on_key(&mut self, kind: KeyKind, down: bool) -> bool {
        let d = |v: &mut u8| if down { *v = v.saturating_add(1) } else { *v = v.saturating_sub(1) };
        match kind {
            KeyKind::Ctrl => d(&mut self.ctrl),
            KeyKind::Alt => d(&mut self.alt),
            KeyKind::Pause => return down && self.ctrl > 0 && self.alt > 0,
            KeyKind::Other => {}
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bbox_two_monitors() {
        let d = Desktop::bounding_box([(0, 0, 1920, 1080), (1920, -200, 2560, 1440)].into_iter()).unwrap();
        assert_eq!(d, Desktop { x: 0, y: -200, w: 4480, h: 1440 });
    }

    #[test]
    fn limiter_blocks_after_fails() {
        let mut l = Limiter::default();
        for _ in 0..MAX_FAILS - 1 {
            l.fail();
        }
        assert!(!l.blocked());
        l.fail();
        assert!(l.blocked());
    }

    #[test]
    fn emergency_hotkey() {
        let mut h = Hotkey::default();
        assert!(!h.on_key(KeyKind::Pause, true));
        h.on_key(KeyKind::Ctrl, true);
        h.on_key(KeyKind::Alt, true);
        assert!(h.on_key(KeyKind::Pause, true));
        h.on_key(KeyKind::Ctrl, false);
        assert!(!h.on_key(KeyKind::Pause, true));
    }
}
