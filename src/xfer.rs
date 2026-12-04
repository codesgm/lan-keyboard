//! Arquivos e imagens do clipboard entre os PCs.
//!
//! - Ao copiar, só os metadados (`Offer`) vão para o outro PC.
//! - O conteúdo só é transferido quando o cursor chega no outro PC (intenção
//!   de colar lá). Copiar e colar no mesmo PC não gasta rede nem disco.
//! - A transferência usa uma conexão TCP própria (o mouse não engasga) e vai
//!   do disco para o disco em pedaços de 64 KiB: memória constante, qualquer
//!   tamanho.
//! - O destino é uma pasta temporária; quando termina, o clipboard local passa
//!   a apontar para ela e o gerenciador de arquivos cola normalmente.

use crate::clipboard::{ClipSetter, Remote};
use crate::remote::Item;
use crate::protocol::{Chunk, Msg, Offer, OfferKind, PROTOCOL_VERSION};
use crate::secure::{self, Opener, Sealer};
use crate::worker::{Shared, TransferInfo};
use anyhow::Context as _;
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

pub const CHUNK: usize = 64 * 1024;
const MAX_ENTRIES: usize = 50_000;
const MAX_DEPTH: usize = 64;
const MAX_PATH_LEN: usize = 4096;
/// Imagem do clipboard (PNG) acima disso não é compartilhada.
pub const MAX_IMAGE_PNG: u64 = 64 << 20;
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const PUSH_WAIT: Duration = Duration::from_secs(30);
/// Quantas pastas recebidas manter (a atual + a anterior, que pode estar sendo colada).
const KEEP_DONE: usize = 2;
const DISK_MARGIN: u64 = 256 << 20;
const PROGRESS_EVERY: Duration = Duration::from_millis(200);
const IMAGE_NAME: &str = "imagem.png";
/// Abaixo disso a transferência é rápida demais para valer notificação.
const NOTIFY_MIN: u64 = 10 << 20;

/// O que foi copiado neste PC (além de texto).
pub enum Content {
    Files(Vec<PathBuf>),
    /// PNG já codificado.
    Image(Vec<u8>),
}

/// Pasta das transferências recebidas. `None` = sem pasta de cache (recurso desligado).
pub fn staging_root() -> Option<PathBuf> {
    dirs::cache_dir().map(|d| d.join("lan-keyboard").join("clip"))
}

/// Linux: onde montar a pasta virtual. Windows: `Some` liga os arquivos
/// virtuais do Explorer (o caminho não é usado). `None` = baixar antes de colar.
pub fn vfs_dir() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    return crate::vfs::mount_dir();
    #[cfg(not(target_os = "linux"))]
    staging_root()
}

#[derive(Clone)]
pub enum Role {
    Server,
    Client { addr: String, port: u16, pin: String },
}

#[derive(Clone)]
pub struct Settings {
    pub enabled: bool,
    pub max_total: u64,
}

impl Settings {
    pub fn from_config(c: &crate::config::Config) -> Self {
        let gb = c.max_transfer_gb.clamp(0.1, 10_000.0) as f64;
        Self { enabled: c.share_clipboard && c.share_files, max_total: (gb * (1u64 << 30) as f64) as u64 }
    }
}

/// Handle p/ o laço de rede. Barato de clonar.
#[derive(Clone)]
pub struct Xfer {
    tx: mpsc::UnboundedSender<Cmd>,
}

pub struct DataConn {
    // Campos públicos: usados também por remote.rs.
    pub reader: OwnedReadHalf,
    pub writer: OwnedWriteHalf,
    pub sealer: Sealer,
    pub opener: Opener,
}

enum Cmd {
    Local(Content),
    LocalText,
    RemoteText,
    Peer(Msg),
    PeerGone,
    Here(bool),
    Data { id: u64, push: bool, random: bool, conn: DataConn },
    Mounted { id: u64, result: anyhow::Result<crate::remote::Remote> },
    Scanned { seq: u64, result: anyhow::Result<(Offer, Source)> },
    Finished { id: u64, result: anyhow::Result<()> },
    Applied { note: String, notify: bool },
    PushTimeout { id: u64 },
}

impl Xfer {
    /// `to_peer`: mensagens de controle que o laço de rede deve enviar ao outro PC.
    /// `root`: pasta das transferências recebidas (`staging_root()`); é apagada ao iniciar.
    /// `vfs_dir`: onde montar a pasta virtual (Linux); `None` = sempre baixar antes.
    pub fn start(
        role: Role,
        settings: Settings,
        shared: Shared,
        clip: Option<ClipSetter>,
        root: Option<PathBuf>,
        vfs_dir: Option<PathBuf>,
    ) -> (Self, mpsc::UnboundedReceiver<Msg>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        if let Some(r) = &root {
            // Restos de execuções anteriores (só a nossa pasta).
            let _ = std::fs::remove_dir_all(r);
        }
        let enabled = settings.enabled && clip.is_some() && root.is_some();
        let actor = Actor {
            role,
            settings: Settings { enabled, ..settings },
            shared,
            clip,
            to_peer: out_tx,
            me: tx.clone(),
            root,
            local_gen: 0,
            outgoing: None,
            incoming: None,
            here: false,
            done: VecDeque::new(),
            latest: None,
            await_random: None,
            #[cfg(target_os = "linux")]
            vfs: if vfs_dir.is_some() { VfsState::NotTried } else { VfsState::Failed },
            vfs_dir,
            mounted: VecDeque::new(),
        };
        tokio::spawn(actor.run(rx));
        (Self { tx }, out_rx)
    }

    fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }
    /// Arquivos/imagem copiados aqui.
    pub fn local(&self, c: Content) {
        self.send(Cmd::Local(c));
    }
    /// Texto copiado aqui (descarta ofertas: vale a cópia mais recente).
    pub fn local_text(&self) {
        self.send(Cmd::LocalText);
    }
    /// Texto chegou do outro PC.
    pub fn remote_text(&self) {
        self.send(Cmd::RemoteText);
    }
    /// `ClipOffer` / `ClipPull` vindos do outro PC.
    pub fn peer(&self, m: Msg) {
        self.send(Cmd::Peer(m));
    }
    pub fn peer_gone(&self) {
        self.send(Cmd::PeerGone);
    }
    /// O cursor está neste PC?
    pub fn set_here(&self, here: bool) {
        self.send(Cmd::Here(here));
    }
    /// Servidor: conexão de dados autenticada.
    pub fn data(&self, id: u64, push: bool, random: bool, conn: DataConn) {
        self.send(Cmd::Data { id, push, random, conn });
    }
}

pub enum Source {
    Files(Vec<Item>),
    Image(Vec<u8>),
}

enum InState {
    Pending,
    AwaitPush,
    Running(AbortHandle),
}

struct Incoming {
    offer: Offer,
    dir: Option<PathBuf>,
    state: InState,
}

struct Actor {
    role: Role,
    settings: Settings,
    shared: Shared,
    clip: Option<ClipSetter>,
    to_peer: mpsc::UnboundedSender<Msg>,
    me: mpsc::UnboundedSender<Cmd>,
    root: Option<PathBuf>,
    /// Invalida varreduras em andamento quando algo novo é copiado.
    local_gen: u64,
    outgoing: Option<(Offer, Arc<Source>)>,
    incoming: Option<Incoming>,
    here: bool,
    done: VecDeque<PathBuf>,
    /// Oferta de arquivos mais recente do outro PC (modo pasta virtual).
    latest: Option<Offer>,
    /// Servidor: esperando o cliente abrir a conexão da oferta (modo pasta virtual).
    await_random: Option<Offer>,
    #[cfg(target_os = "linux")]
    vfs: VfsState,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    vfs_dir: Option<PathBuf>,
    /// Ofertas montadas na pasta virtual, da mais antiga para a mais nova.
    mounted: VecDeque<u64>,
}

#[cfg(target_os = "linux")]
enum VfsState {
    NotTried,
    Ready(crate::vfs::Vfs),
    Failed,
}

/// Ofertas antigas que continuam montadas (uma cópia pode estar em andamento).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const KEEP_MOUNTED: usize = 3;

fn random_id() -> u64 {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).expect("RNG do SO");
    u64::from_le_bytes(b)
}

impl Actor {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Cmd>) {
        while let Some(cmd) = rx.recv().await {
            self.handle(cmd);
        }
        self.cancel_incoming();
    }

    fn note(&self, s: impl Into<String>) {
        let s = s.into();
        log::info!("clipboard: {s}");
        self.shared.update(|st| st.transfer_note = Some(s));
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Local(content) => {
                self.latest = None;
                self.cancel_incoming();
                self.local_gen += 1;
                self.outgoing = None;
                if !self.settings.enabled {
                    return;
                }
                let seq = self.local_gen;
                let me = self.me.clone();
                tokio::task::spawn_blocking(move || {
                    let result = build_source(content);
                    let _ = me.send(Cmd::Scanned { seq, result });
                });
            }
            Cmd::LocalText => {
                self.latest = None;
                self.cancel_incoming();
                self.local_gen += 1;
                self.outgoing = None;
            }
            Cmd::RemoteText => {
                self.latest = None;
                self.cancel_incoming();
            }
            Cmd::Scanned { seq, result } => {
                if seq != self.local_gen {
                    return;
                }
                match result {
                    Ok((mut offer, src)) => {
                        offer.id = random_id();
                        log::info!("clipboard: oferecendo {} itens, {}", offer.count, human(offer.total));
                        let _ = self.to_peer.send(Msg::ClipOffer(offer.clone()));
                        self.outgoing = Some((offer, Arc::new(src)));
                    }
                    Err(e) => self.note(format!("não deu para compartilhar o que foi copiado: {e:#}")),
                }
            }
            Cmd::Peer(Msg::ClipOffer(offer)) => self.on_offer(offer),
            Cmd::Peer(Msg::ClipPull { id, random }) => self.on_pull(id, random),
            Cmd::Peer(_) => {}
            Cmd::PeerGone => {
                self.cancel_incoming();
                self.outgoing = None;
                self.latest = None;
                self.await_random = None;
                self.unmount_all();
            }
            Cmd::Here(h) => {
                if h != self.here {
                    self.here = h;
                    self.maybe_start();
                }
            }
            Cmd::Data { id, push, random, conn } => self.on_data(id, push, random, conn),
            Cmd::Mounted { id, result } => self.on_mounted(id, result),
            Cmd::Finished { id, result } => self.on_finished(id, result),
            Cmd::Applied { note, notify } => {
                if notify {
                    crate::notify::show("Pronto para colar", &note);
                }
                self.note(note);
            }
            Cmd::PushTimeout { id } if self.await_random.as_ref().is_some_and(|o| o.id == id) => {
                self.await_random = None;
                self.note("o outro PC não respondeu ao pedido dos arquivos");
            }
            Cmd::PushTimeout { id } => {
                if let Some(inc) = &self.incoming {
                    if inc.offer.id == id && matches!(inc.state, InState::AwaitPush) {
                        self.cancel_incoming();
                        self.note("o outro PC não enviou os arquivos");
                    }
                }
            }
        }
    }

    fn on_offer(&mut self, offer: Offer) {
        self.cancel_incoming();
        if !self.settings.enabled {
            return;
        }
        let valid = match offer.kind {
            OfferKind::Image => offer.count == 1 && offer.total <= MAX_IMAGE_PNG,
            OfferKind::Files => offer.count >= 1 && offer.count as usize <= MAX_ENTRIES,
        };
        if !valid {
            log::warn!("clipboard: oferta inválida ignorada: {offer:?}");
            return;
        }
        if offer.kind == OfferKind::Files && self.vfs_ready() {
            log::info!("clipboard: oferta recebida: {} itens, {} (pasta virtual)", offer.count, human(offer.total));
            self.latest = Some(offer.clone());
            return self.open_remote(offer);
        }
        if offer.total > self.settings.max_total {
            self.note(format!(
                "arquivos copiados no outro PC ({}) passam do limite de {}; ajuste em Ajustes",
                human(offer.total),
                human(self.settings.max_total)
            ));
            return;
        }
        log::info!("clipboard: oferta recebida: {} itens, {}", offer.count, human(offer.total));
        self.incoming = Some(Incoming { offer, dir: None, state: InState::Pending });
        self.maybe_start();
    }

    /// Começa a baixar a oferta pendente quando o cursor está aqui.
    fn maybe_start(&mut self) {
        if !self.here {
            return;
        }
        let offer = match &self.incoming {
            Some(Incoming { offer, state: InState::Pending, .. }) => offer.clone(),
            _ => return,
        };
        let Some(root) = self.root.clone() else { return };
        let dir = root.join(format!("{:016x}", random_id()));
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.incoming = None;
            return self.note(format!("não deu para criar a pasta temporária: {e}"));
        }
        if let Some(free) = free_space(&dir) {
            if free < offer.total.saturating_add(DISK_MARGIN) {
                let _ = std::fs::remove_dir_all(&dir);
                self.incoming = None;
                return self.note(format!("sem espaço em disco para receber {} (livre: {})", human(offer.total), human(free)));
            }
        }
        let id = offer.id;
        let state = match &self.role {
            Role::Client { addr, port, pin } => {
                let (addr, port, pin) = (addr.clone(), *port, pin.clone());
                let (me, shared, dir) = (self.me.clone(), self.shared.clone(), dir.clone());
                let task = tokio::spawn(async move {
                    let result = async {
                        let mut c = connect_data(&addr, port, &pin).await?;
                        send(&mut c.writer, &mut c.sealer, &Msg::DataHello { version: PROTOCOL_VERSION, id, push: false, random: false }).await?;
                        receive(&mut c.reader, &mut c.opener, &dir, &offer, &shared).await
                    }
                    .await;
                    let _ = me.send(Cmd::Finished { id, result });
                });
                InState::Running(task.abort_handle())
            }
            Role::Server => {
                let _ = self.to_peer.send(Msg::ClipPull { id, random: false });
                let me = self.me.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(PUSH_WAIT).await;
                    let _ = me.send(Cmd::PushTimeout { id });
                });
                InState::AwaitPush
            }
        };
        if let Some(inc) = self.incoming.as_mut() {
            inc.dir = Some(dir);
            inc.state = state;
        }
    }

    /// Pasta virtual disponível? Monta na primeira vez.
    #[cfg(target_os = "linux")]
    fn vfs_ready(&mut self) -> bool {
        if matches!(self.vfs, VfsState::NotTried) {
            let dir = self.vfs_dir.clone().expect("vfs_dir");
            self.vfs = match crate::vfs::Vfs::mount(tokio::runtime::Handle::current(), dir) {
                Ok(v) => VfsState::Ready(v),
                Err(e) => {
                    log::warn!("clipboard: pasta virtual indisponível ({e:#}); arquivos serão baixados antes de colar");
                    VfsState::Failed
                }
            };
        }
        matches!(self.vfs, VfsState::Ready(_))
    }

    /// Windows: arquivos virtuais no clipboard (sempre disponível).
    #[cfg(not(target_os = "linux"))]
    fn vfs_ready(&mut self) -> bool {
        cfg!(windows) && self.vfs_dir.is_some()
    }

    fn unmount_all(&mut self) {
        #[cfg(target_os = "linux")]
        if let VfsState::Ready(v) = &self.vfs {
            for id in self.mounted.drain(..) {
                v.remove(id);
            }
        }
        self.mounted.clear();
    }

    /// Pede a lista de arquivos da oferta e deixa a conexão aberta para leituras.
    fn open_remote(&mut self, offer: Offer) {
        let id = offer.id;
        match &self.role {
            Role::Client { addr, port, pin } => {
                let (addr, port, pin, me) = (addr.clone(), *port, pin.clone(), self.me.clone());
                tokio::spawn(async move {
                    let result = async {
                        let mut c = connect_data(&addr, port, &pin).await?;
                        let hello = Msg::DataHello { version: PROTOCOL_VERSION, id, push: false, random: true };
                        send(&mut c.writer, &mut c.sealer, &hello).await?;
                        crate::remote::open(c, &offer).await
                    }
                    .await;
                    let _ = me.send(Cmd::Mounted { id, result });
                });
            }
            Role::Server => {
                let _ = self.to_peer.send(Msg::ClipPull { id, random: true });
                self.await_random = Some(offer);
                let me = self.me.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(PUSH_WAIT).await;
                    let _ = me.send(Cmd::PushTimeout { id });
                });
            }
        }
    }

    fn on_mounted(&mut self, id: u64, result: anyhow::Result<crate::remote::Remote>) {
        let remote = match result {
            Ok(r) => r,
            Err(e) => {
                if self.latest.as_ref().is_some_and(|o| o.id == id) {
                    self.note(format!("não deu para abrir os arquivos do outro PC: {e:#}"));
                }
                return;
            }
        };
        // Copiaram outra coisa nesse meio-tempo: descarta (fecha a conexão).
        let Some(offer) = self.latest.clone().filter(|o| o.id == id) else { return };
        #[cfg(target_os = "linux")]
        {
            let VfsState::Ready(v) = &self.vfs else { return };
            match v.add(id, remote) {
                Ok(paths) => {
                    self.mounted.push_back(id);
                    while self.mounted.len() > KEEP_MOUNTED {
                        if let Some(old) = self.mounted.pop_front() {
                            v.remove(old);
                        }
                    }
                    if let Some(c) = &self.clip {
                        c.set(Remote::Files(paths));
                    }
                    let what = match offer.names.as_slice() {
                        [one] => one.clone(),
                        many => plural(many.len(), "item", "itens"),
                    };
                    self.note(format!("{what} ({}) pronto para colar; a cópia vai direto do outro PC", human(offer.total)));
                }
                Err(e) => self.note(format!("falha na pasta virtual: {e:#}")),
            }
        }
        #[cfg(windows)]
        {
            if let Some(c) = &self.clip {
                let files = crate::vclip_windows::Files {
                    reader: crate::remote::Reader::new(remote),
                    rt: tokio::runtime::Handle::current(),
                };
                c.set(Remote::Virtual(files));
            }
            let what = match offer.names.as_slice() {
                [one] => one.clone(),
                many => plural(many.len(), "item", "itens"),
            };
            self.note(format!("{what} ({}) pronto para colar; a cópia vai direto do outro PC", human(offer.total)));
        }
    }

    /// Cliente: servidor quer a nossa oferta.
    fn on_pull(&mut self, id: u64, random: bool) {
        let Role::Client { addr, port, pin } = &self.role else { return };
        if random {
            let Some((_, src)) = self.outgoing.clone().filter(|(o, _)| o.id == id) else {
                log::info!("clipboard: pedido de oferta antiga ignorado");
                return;
            };
            let (addr, port, pin) = (addr.clone(), *port, pin.clone());
            tokio::spawn(async move {
                let r = async {
                    let mut c = connect_data(&addr, port, &pin).await?;
                    let hello = Msg::DataHello { version: PROTOCOL_VERSION, id, push: true, random: true };
                    send(&mut c.writer, &mut c.sealer, &hello).await?;
                    serve_source(c, &src).await
                }
                .await;
                if let Err(e) = r {
                    log::warn!("clipboard: servir arquivos falhou: {e:#}");
                }
            });
            return;
        }
        let Some((offer, src)) = self.outgoing.clone().filter(|(o, _)| o.id == id) else {
            log::info!("clipboard: pedido de oferta antiga ignorado");
            return;
        };
        let (addr, port, pin, shared) = (addr.clone(), *port, pin.clone(), self.shared.clone());
        tokio::spawn(async move {
            let r = async {
                let mut c = connect_data(&addr, port, &pin).await?;
                send(&mut c.writer, &mut c.sealer, &Msg::DataHello { version: PROTOCOL_VERSION, id, push: true, random: false }).await?;
                stream_out(&mut c.writer, &mut c.sealer, &src, &offer, &shared).await
            }
            .await;
            if let Err(e) = r {
                log::warn!("clipboard: envio falhou: {e:#}");
            }
        });
    }

    /// Servidor: conexão de dados do cliente.
    fn on_data(&mut self, id: u64, push: bool, random: bool, mut conn: DataConn) {
        if random {
            if push {
                // Cliente tem os arquivos e veio responder ao nosso ClipPull.
                let Some(offer) = self.await_random.take().filter(|o| o.id == id) else {
                    return; // pedido antigo; descartar fecha a conexão
                };
                let me = self.me.clone();
                tokio::spawn(async move {
                    let result = crate::remote::open(conn, &offer).await;
                    let _ = me.send(Cmd::Mounted { id, result });
                });
            } else {
                // Cliente quer ler a nossa oferta.
                let Some((_, src)) = self.outgoing.clone().filter(|(o, _)| o.id == id) else {
                    return;
                };
                tokio::spawn(async move {
                    if let Err(e) = serve_source(conn, &src).await {
                        log::warn!("clipboard: servir arquivos falhou: {e:#}");
                    }
                });
            }
            return;
        }
        if push {
            let ok = self.incoming.as_ref().is_some_and(|i| i.offer.id == id && matches!(i.state, InState::AwaitPush));
            if !ok {
                tokio::spawn(async move {
                    let _ = send(&mut conn.writer, &mut conn.sealer, &Msg::FileAbort("oferta expirada".into())).await;
                });
                return;
            }
            let inc = self.incoming.as_mut().unwrap();
            let dir = inc.dir.clone().expect("dir criada em maybe_start");
            let offer = inc.offer.clone();
            let (me, shared) = (self.me.clone(), self.shared.clone());
            let task = tokio::spawn(async move {
                let result = receive(&mut conn.reader, &mut conn.opener, &dir, &offer, &shared).await;
                let _ = me.send(Cmd::Finished { id, result });
            });
            inc.state = InState::Running(task.abort_handle());
        } else {
            let Some((offer, src)) = self.outgoing.clone().filter(|(o, _)| o.id == id) else {
                tokio::spawn(async move {
                    let _ = send(&mut conn.writer, &mut conn.sealer, &Msg::FileAbort("oferta expirada".into())).await;
                });
                return;
            };
            let shared = self.shared.clone();
            tokio::spawn(async move {
                if let Err(e) = stream_out(&mut conn.writer, &mut conn.sealer, &src, &offer, &shared).await {
                    log::warn!("clipboard: envio falhou: {e:#}");
                }
            });
        }
    }

    fn on_finished(&mut self, id: u64, result: anyhow::Result<()>) {
        self.shared.update(|s| s.transfer = None);
        let current = self.incoming.as_ref().is_some_and(|i| i.offer.id == id && matches!(i.state, InState::Running(_)));
        if !current {
            return; // cancelada; cancel_incoming já limpou
        }
        let inc = self.incoming.take().unwrap();
        let dir = inc.dir.expect("dir");
        if let Err(e) = result {
            remove_later(dir);
            let msg = format!("falha ao receber: {e:#}");
            crate::notify::show("Falha ao receber do outro PC", &format!("{e:#}"));
            return self.note(msg);
        }
        let Some(clip) = self.clip.clone() else { return };
        // Pastas antigas (mantém a atual e a anterior).
        self.done.push_back(dir.clone());
        while self.done.len() > KEEP_DONE {
            remove_later(self.done.pop_front().unwrap());
        }
        let me = self.me.clone();
        let offer = inc.offer;
        let notify = offer.total >= NOTIFY_MIN;
        tokio::task::spawn_blocking(move || {
            let note = match apply(&clip, &dir, &offer) {
                Ok(n) => n,
                Err(e) => format!("falha ao colocar no clipboard: {e:#}"),
            };
            let _ = me.send(Cmd::Applied { note, notify });
        });
    }

    fn cancel_incoming(&mut self) {
        let Some(inc) = self.incoming.take() else { return };
        if let InState::Running(h) = &inc.state {
            h.abort();
            self.shared.update(|s| s.transfer = None);
            log::info!("clipboard: transferência cancelada (copiaram outra coisa)");
        }
        if let Some(d) = inc.dir {
            remove_later(d);
        }
    }
}

async fn serve_source(conn: DataConn, src: &Source) -> anyhow::Result<()> {
    match src {
        Source::Files(items) => crate::remote::serve(conn, items).await,
        Source::Image(_) => anyhow::bail!("imagem não usa pasta virtual"),
    }
}

#[cfg(test)]
pub fn test_build(paths: Vec<PathBuf>) -> (Offer, Arc<Source>) {
    let (o, s) = build_source(Content::Files(paths)).unwrap();
    (o, Arc::new(s))
}

#[cfg(test)]
pub async fn test_serve(conn: DataConn, src: Arc<Source>) -> anyhow::Result<()> {
    serve_source(conn, &src).await
}

#[cfg(test)]
pub async fn test_connect(addr: &str, port: u16, pin: &str, id: u64) -> anyhow::Result<DataConn> {
    let mut c = connect_data(addr, port, pin).await?;
    send(&mut c.writer, &mut c.sealer, &Msg::DataHello { version: PROTOCOL_VERSION, id, push: false, random: true }).await?;
    Ok(c)
}

/// Remove pasta temporária fora do laço (espera arquivos abertos fecharem).
fn remove_later(dir: PathBuf) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(e) = std::fs::remove_dir_all(&dir) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    log::warn!("clipboard: não removeu {}: {e}", dir.display());
                }
            }
        })
        .await;
    });
}

/// Põe o que chegou no clipboard local.
fn apply(clip: &ClipSetter, dir: &Path, offer: &Offer) -> anyhow::Result<String> {
    match offer.kind {
        OfferKind::Image => {
            let path = dir.join(IMAGE_NAME);
            let mut reader = image::ImageReader::open(&path)?.with_guessed_format()?;
            let mut lim = image::Limits::default();
            lim.max_image_width = Some(8192);
            lim.max_image_height = Some(8192);
            lim.max_alloc = Some(300 << 20);
            reader.limits(lim);
            let img = reader.decode().context("imagem inválida")?.into_rgba8();
            let (w, h) = (img.width() as usize, img.height() as usize);
            clip.set(Remote::Image { w, h, rgba: img.into_raw() });
            Ok(format!("imagem {w}×{h} pronta para colar"))
        }
        OfferKind::Files => {
            let mut tops: Vec<PathBuf> = std::fs::read_dir(dir)?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
            tops.sort();
            anyhow::ensure!(!tops.is_empty(), "nada recebido");
            let n = tops.len();
            clip.set(Remote::Files(tops));
            Ok(format!("{} pronto(s) para colar ({})", plural(n, "item", "itens"), human(offer.total)))
        }
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

pub fn human(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{b} B") } else { format!("{v:.1} {}", U[i]) }
}

// ---------------------------------------------------------------- varredura

fn build_source(content: Content) -> anyhow::Result<(Offer, Source)> {
    match content {
        Content::Image(png) => {
            anyhow::ensure!(png.len() as u64 <= MAX_IMAGE_PNG, "imagem grande demais");
            let offer = Offer { id: 0, kind: OfferKind::Image, total: png.len() as u64, count: 1, names: vec![IMAGE_NAME.into()] };
            Ok((offer, Source::Image(png)))
        }
        Content::Files(paths) => {
            let (items, total, names) = scan(&paths)?;
            anyhow::ensure!(!items.is_empty(), "nenhum arquivo legível");
            let offer = Offer { id: 0, kind: OfferKind::Files, total, count: items.len() as u32, names };
            Ok((offer, Source::Files(items)))
        }
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "sem-nome".into())
}

fn mtime(md: &std::fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn is_exec(md: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    md.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_exec(_: &std::fs::Metadata) -> bool {
    false
}

/// Lista arquivos e pastas. Não segue links simbólicos (não vaza o que não foi copiado).
fn scan(paths: &[PathBuf]) -> anyhow::Result<(Vec<Item>, u64, Vec<String>)> {
    let mut items = Vec::new();
    let mut total = 0u64;
    let mut names = Vec::new();
    let mut used = HashSet::new();
    for p in paths {
        let md = std::fs::symlink_metadata(p).with_context(|| format!("{}", p.display()))?;
        if md.file_type().is_symlink() {
            log::info!("clipboard: link simbólico ignorado: {}", p.display());
            continue;
        }
        // Nomes de 1º nível iguais (pastas diferentes): "a.txt", "a (2).txt".
        let base = file_name(p);
        let mut name = base.clone();
        let mut n = 2;
        while !used.insert(name.clone()) {
            name = match base.rsplit_once('.') {
                Some((stem, ext)) if !stem.is_empty() => format!("{stem} ({n}).{ext}"),
                _ => format!("{base} ({n})"),
            };
            n += 1;
        }
        names.push(name.clone());
        if md.is_dir() {
            walk(p, &name, 1, &mut items, &mut total)?;
        } else if md.is_file() {
            items.push(Item { rel: name, abs: p.clone(), dir: false, size: md.len(), exec: is_exec(&md), mtime: mtime(&md) });
            total += md.len();
        }
        anyhow::ensure!(items.len() <= MAX_ENTRIES, "mais de {MAX_ENTRIES} arquivos");
    }
    Ok((items, total, names))
}

fn walk(dir: &Path, rel: &str, depth: usize, items: &mut Vec<Item>, total: &mut u64) -> anyhow::Result<()> {
    anyhow::ensure!(depth <= MAX_DEPTH, "pastas aninhadas demais");
    let mt = std::fs::metadata(dir).map(|m| mtime(&m)).unwrap_or(0);
    items.push(Item { rel: rel.to_owned(), abs: dir.to_owned(), dir: true, size: 0, exec: false, mtime: mt });
    let mut entries: Vec<_> = match std::fs::read_dir(dir) {
        Ok(rd) => rd.filter_map(|e| e.ok()).collect(),
        Err(e) => {
            log::warn!("clipboard: pasta ilegível ignorada {}: {e}", dir.display());
            return Ok(());
        }
    };
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        anyhow::ensure!(items.len() < MAX_ENTRIES, "mais de {MAX_ENTRIES} arquivos");
        let Ok(ft) = e.file_type() else { continue };
        let child = format!("{rel}/{}", e.file_name().to_string_lossy());
        if ft.is_symlink() {
            continue;
        } else if ft.is_dir() {
            walk(&e.path(), &child, depth + 1, items, total)?;
        } else if ft.is_file() {
            let Ok(md) = e.metadata() else { continue };
            items.push(Item { rel: child, abs: e.path(), dir: false, size: md.len(), exec: is_exec(&md), mtime: mtime(&md) });
            *total += md.len();
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- rede

async fn send(w: &mut OwnedWriteHalf, s: &mut Sealer, m: &Msg) -> anyhow::Result<()> {
    let frame = s.seal(m)?;
    tokio::time::timeout(IO_TIMEOUT, w.write_all(&frame)).await.context("timeout de envio")??;
    Ok(())
}

async fn recv(r: &mut OwnedReadHalf, o: &mut Opener) -> anyhow::Result<Msg> {
    tokio::time::timeout(IO_TIMEOUT, o.read(r)).await.context("timeout de recebimento")?
}

/// Cliente: abre conexão de dados autenticada com o PIN.
async fn connect_data(addr: &str, port: u16, pin: &str) -> anyhow::Result<DataConn> {
    let sock = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect((addr.trim(), port)))
        .await
        .context("timeout ao conectar")??;
    sock.set_nodelay(true)?;
    let (mut reader, mut writer) = sock.into_split();
    let (sealer, mut opener) = tokio::time::timeout(Duration::from_secs(5), secure::handshake(&mut reader, &mut writer, pin, false))
        .await
        .context("timeout no handshake")??;
    match tokio::time::timeout(Duration::from_secs(5), opener.read(&mut reader)).await.context("timeout")?? {
        Msg::Hello { version, .. } if version == PROTOCOL_VERSION => {}
        other => anyhow::bail!("resposta inesperada do servidor: {other:?}"),
    }
    Ok(DataConn { reader, writer, sealer, opener })
}

struct Progress<'a> {
    shared: &'a Shared,
    sending: bool,
    label: String,
    total: u64,
    done: u64,
    last: Instant,
    started: Instant,
}

impl<'a> Progress<'a> {
    fn new(shared: &'a Shared, sending: bool, offer: &Offer) -> Self {
        let label = match (offer.kind, offer.names.as_slice()) {
            (OfferKind::Image, _) => "imagem".to_string(),
            (_, [one]) => one.clone(),
            (_, many) => plural(many.len(), "item", "itens"),
        };
        let now = Instant::now();
        let p = Self { shared, sending, label, total: offer.total, done: 0, last: now, started: now };
        p.publish();
        if !sending && offer.total >= NOTIFY_MIN {
            crate::notify::show(
                &format!("Recebendo {}", p.label),
                &format!("{} do outro PC. O progresso aparece no lan-keyboard.", human(offer.total)),
            );
        }
        p
    }
    fn add(&mut self, n: u64) {
        self.done += n;
        if self.last.elapsed() >= PROGRESS_EVERY {
            self.last = Instant::now();
            self.publish();
        }
    }
    fn publish(&self) {
        let info = TransferInfo {
            sending: self.sending,
            label: self.label.clone(),
            done: self.done,
            total: self.total,
            started: self.started,
        };
        self.shared.update(|s| s.transfer = Some(info));
    }
}

impl Drop for Progress<'_> {
    fn drop(&mut self) {
        self.shared.update(|s| s.transfer = None);
    }
}

/// Envia a oferta lendo do disco em pedaços de 64 KiB.
async fn stream_out(w: &mut OwnedWriteHalf, s: &mut Sealer, src: &Source, offer: &Offer, shared: &Shared) -> anyhow::Result<()> {
    let mut prog = Progress::new(shared, true, offer);
    let r = async {
        match src {
            Source::Image(png) => {
                send(w, s, &Msg::FileEntry { path: IMAGE_NAME.into(), dir: false, size: png.len() as u64, exec: false, mtime: 0 }).await?;
                for c in png.chunks(CHUNK) {
                    send(w, s, &Msg::FileChunk(Chunk(c.to_vec()))).await?;
                    prog.add(c.len() as u64);
                }
            }
            Source::Files(items) => {
                let mut buf = vec![0u8; CHUNK];
                for it in items {
                    send(w, s, &Msg::FileEntry { path: it.rel.clone(), dir: it.dir, size: it.size, exec: it.exec, mtime: it.mtime }).await?;
                    if it.dir {
                        continue;
                    }
                    let mut f = tokio::fs::File::open(&it.abs).await.with_context(|| format!("abrir {}", it.abs.display()))?;
                    // Envia exatamente o tamanho anunciado (o arquivo pode mudar no meio).
                    let mut left = it.size;
                    while left > 0 {
                        let want = (left as usize).min(CHUNK);
                        let n = f.read(&mut buf[..want]).await?;
                        anyhow::ensure!(n > 0, "{} diminuiu durante a cópia", it.abs.display());
                        send(w, s, &Msg::FileChunk(Chunk(buf[..n].to_vec()))).await?;
                        left -= n as u64;
                        prog.add(n as u64);
                    }
                }
            }
        }
        send(w, s, &Msg::FileDone).await
    }
    .await;
    if let Err(e) = &r {
        let _ = send(w, s, &Msg::FileAbort(format!("{e:#}"))).await;
    }
    r
}

/// Recebe a oferta gravando direto no disco em `dest`.
async fn receive(r: &mut OwnedReadHalf, o: &mut Opener, dest: &Path, offer: &Offer, shared: &Shared) -> anyhow::Result<()> {
    let mut prog = Progress::new(shared, false, offer);
    let mut received = 0u64;
    let mut entries = 0usize;
    loop {
        match recv(r, o).await? {
            Msg::FileEntry { path, dir, size, exec, mtime: _ } => {
                entries += 1;
                anyhow::ensure!(entries <= offer.count as usize, "mais itens que o anunciado");
                if offer.kind == OfferKind::Image {
                    anyhow::ensure!(!dir && path == IMAGE_NAME, "imagem inválida");
                }
                let rel = sanitize(&path)?;
                let full = dest.join(&rel);
                anyhow::ensure!(full.starts_with(dest), "caminho inválido");
                if dir {
                    tokio::fs::create_dir_all(&full).await?;
                    continue;
                }
                anyhow::ensure!(received.saturating_add(size) <= offer.total, "mais dados que o anunciado");
                if let Some(parent) = full.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                let f = tokio::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&full)
                    .await
                    .with_context(|| format!("criar {}", rel.display()))?;
                let mut out = BufWriter::with_capacity(CHUNK * 4, f);
                let mut left = size;
                while left > 0 {
                    match recv(r, o).await? {
                        Msg::FileChunk(Chunk(d)) => {
                            anyhow::ensure!(!d.is_empty() && d.len() as u64 <= left, "pedaço inválido");
                            out.write_all(&d).await?;
                            left -= d.len() as u64;
                            received += d.len() as u64;
                            prog.add(d.len() as u64);
                        }
                        Msg::FileAbort(e) => anyhow::bail!("o outro PC cancelou: {e}"),
                        other => anyhow::bail!("protocolo: esperava dados, veio {other:?}"),
                    }
                }
                out.flush().await?;
                drop(out);
                set_exec(&full, exec).await;
            }
            Msg::FileDone => break,
            Msg::FileAbort(e) => anyhow::bail!("o outro PC cancelou: {e}"),
            other => anyhow::bail!("protocolo: veio {other:?}"),
        }
    }
    anyhow::ensure!(received == offer.total, "recebido {received} de {} bytes", offer.total);
    anyhow::ensure!(entries > 0, "nada recebido");
    Ok(())
}

#[cfg(unix)]
async fn set_exec(p: &Path, exec: bool) {
    if exec {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).await;
    }
}

#[cfg(not(unix))]
async fn set_exec(_: &Path, _: bool) {}

// ---------------------------------------------------------------- segurança de caminhos

/// Caminho relativo vindo do outro PC -> caminho seguro dentro da pasta temporária.
/// Recusa absolutos, `..`, `.` e vazios; troca caracteres que o SO não aceita.
pub fn sanitize(path: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(!path.is_empty() && path.len() <= MAX_PATH_LEN, "caminho inválido");
    let mut out = PathBuf::new();
    for (depth, comp) in path.split('/').enumerate() {
        anyhow::ensure!(depth < MAX_DEPTH, "caminho fundo demais");
        anyhow::ensure!(!comp.is_empty() && comp != "." && comp != "..", "caminho inválido: {path:?}");
        anyhow::ensure!(comp.len() <= 255, "nome longo demais");
        out.push(fix_component(comp));
    }
    Ok(out)
}

fn fix_component(c: &str) -> String {
    // Separadores do outro SO e caracteres de controle nunca passam.
    let mut s: String = c.chars().map(|ch| if ch == '\\' || ch == '\0' || ch.is_control() { '_' } else { ch }).collect();
    if cfg!(windows) {
        s = s.chars().map(|ch| if "<>:\"|?*".contains(ch) { '_' } else { ch }).collect();
        while s.ends_with('.') || s.ends_with(' ') {
            s.pop();
        }
        if s.is_empty() {
            s = "_".into();
        }
        let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4 && stem.as_bytes()[3].is_ascii_digit());
        if reserved {
            s.insert(0, '_');
        }
    }
    if s == "." || s == ".." {
        s = "_".into();
    }
    s
}

// ---------------------------------------------------------------- disco

#[cfg(target_os = "linux")]
fn free_space(p: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st.f_bavail as u64 * st.f_frsize as u64)
}

#[cfg(windows)]
fn free_space(p: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows::core::PCWSTR;
    let w: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut avail = 0u64;
    unsafe { GetDiskFreeSpaceExW(PCWSTR(w.as_ptr()), Some(&mut avail), None, None) }.ok()?;
    Some(avail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_rejects_escapes() {
        for bad in ["", "..", "a/../b", "/etc/passwd", "a//b", "./a", "a/."] {
            assert!(sanitize(bad).is_err(), "{bad:?} devia ser recusado");
        }
        assert_eq!(sanitize("pasta/sub/a.txt").unwrap(), PathBuf::from("pasta").join("sub").join("a.txt"));
        // Barra invertida não vira separador.
        assert_eq!(sanitize("a\\..\\b").unwrap(), PathBuf::from("a_.._b"));
        assert!(!sanitize("x/a\\..\\..\\b").unwrap().components().any(|c| c == std::path::Component::ParentDir));
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human(512), "512 B");
        assert_eq!(human(1536), "1.5 KB");
        assert_eq!(human(3 << 30), "3.0 GB");
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lankb-test-{name}-{:x}", random_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn scan_skips_symlinks_and_dedupes() {
        let d = tmp("scan");
        std::fs::create_dir_all(d.join("a/sub")).unwrap();
        std::fs::create_dir_all(d.join("b")).unwrap();
        std::fs::write(d.join("a/x.txt"), b"12345").unwrap();
        std::fs::write(d.join("a/sub/y.bin"), vec![7u8; 1000]).unwrap();
        std::fs::write(d.join("b/x.txt"), b"9").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/passwd", d.join("a/vaza")).unwrap();
        let (items, total, names) = scan(&[d.join("a"), d.join("a/x.txt"), d.join("b/x.txt")]).unwrap();
        assert_eq!(total, 5 + 1000 + 5 + 1);
        assert_eq!(names, vec!["a", "x.txt", "x (2).txt"]);
        assert!(items.iter().all(|i| !i.rel.contains("vaza")));
        assert!(items.iter().any(|i| i.rel == "a/sub/y.bin" && i.size == 1000));
        std::fs::remove_dir_all(d).unwrap();
    }

    fn vm_hwm_kb() -> u64 {
        let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        s.lines()
            .find(|l| l.starts_with("VmHWM:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }

    /// Transfere uma pasta com um arquivo de 300 MB pela rede local cifrada e
    /// confere conteúdo e que a memória não cresce com o tamanho do arquivo.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn roundtrip_big_file_constant_memory() {
        use tokio::io::AsyncWriteExt as _;
        let srcdir = tmp("src");
        std::fs::create_dir_all(srcdir.join("pasta/sub")).unwrap();
        std::fs::write(srcdir.join("pasta/sub/pequeno.txt"), b"ola").unwrap();
        let big = srcdir.join("pasta/grande.bin");
        {
            let mut f = tokio::fs::File::create(&big).await.unwrap();
            let block: Vec<u8> = (0..CHUNK).map(|i| (i * 31 % 251) as u8).collect();
            for _ in 0..(300 << 20) / CHUNK {
                f.write_all(&block).await.unwrap();
            }
            // tokio::fs::File grava em segundo plano: sem isso o tamanho ainda não é o final.
            f.flush().await.unwrap();
            f.sync_all().await.unwrap();
        }
        let (offer, source) = build_source(Content::Files(vec![srcdir.join("pasta")])).unwrap();
        let offer = Offer { id: 1, ..offer };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shared = Shared::new(None);
        let sh2 = shared.clone();
        let (o2, src) = (offer.clone(), Arc::new(source));
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (mut r, mut w) = sock.into_split();
            let (mut s, _o) = secure::handshake(&mut r, &mut w, "123456", true).await.unwrap();
            stream_out(&mut w, &mut s, &src, &o2, &sh2).await.unwrap();
        });
        let before = vm_hwm_kb();
        // Amostra o progresso publicado para a GUI durante a transferência.
        let (sh3, stop) = (shared.clone(), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let stop2 = stop.clone();
        let sampler = tokio::spawn(async move {
            let mut seen = Vec::new();
            while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
                if let Some(t) = sh3.read(|s| s.transfer.clone()) {
                    seen.push(t.done);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            seen
        });
        let sock = TcpStream::connect(addr).await.unwrap();
        let (mut r, mut w) = sock.into_split();
        let (_s, mut o) = secure::handshake(&mut r, &mut w, "123456", false).await.unwrap();
        let dest = tmp("dest");
        receive(&mut r, &mut o, &dest, &offer, &shared).await.unwrap();
        server.await.unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let seen = sampler.await.unwrap();
        assert!(seen.iter().any(|&d| d > 0 && d < offer.total), "progresso intermediário não publicado: {seen:?}");
        assert!(shared.read(|s| s.transfer.is_none()), "progresso não foi limpo no fim");
        let grew_mb = vm_hwm_kb().saturating_sub(before) / 1024;

        assert_eq!(std::fs::read(dest.join("pasta/sub/pequeno.txt")).unwrap(), b"ola");
        let a = std::fs::metadata(&big).unwrap().len();
        let b = std::fs::metadata(dest.join("pasta/grande.bin")).unwrap().len();
        assert_eq!(a, b);
        // Compara conteúdo em blocos (sem carregar tudo).
        {
            use std::io::Read;
            let (mut fa, mut fb) = (std::fs::File::open(&big).unwrap(), std::fs::File::open(dest.join("pasta/grande.bin")).unwrap());
            let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
            loop {
                let n = fa.read(&mut ba).unwrap();
                assert_eq!(fb.read(&mut bb[..n]).unwrap(), n);
                assert_eq!(ba[..n], bb[..n]);
                if n == 0 {
                    break;
                }
            }
        }
        println!("pico de memória cresceu {grew_mb} MB transferindo 300 MB");
        assert!(grew_mb < 40, "memória cresceu {grew_mb} MB");
        std::fs::remove_dir_all(srcdir).unwrap();
        std::fs::remove_dir_all(dest).unwrap();
    }

    /// Receptor recusa caminho malicioso mesmo com PIN certo.
    #[tokio::test]
    async fn receive_rejects_traversal() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (mut r, mut w) = sock.into_split();
            let (mut s, _o) = secure::handshake(&mut r, &mut w, "123456", true).await.unwrap();
            let _ = send(&mut w, &mut s, &Msg::FileEntry { path: "../fora.txt".into(), dir: false, size: 1, exec: false, mtime: 0 }).await;
        });
        let sock = TcpStream::connect(addr).await.unwrap();
        let (mut r, mut w) = sock.into_split();
        let (_s, mut o) = secure::handshake(&mut r, &mut w, "123456", false).await.unwrap();
        let dest = tmp("trav");
        let offer = Offer { id: 1, kind: OfferKind::Files, total: 1, count: 1, names: vec![] };
        assert!(receive(&mut r, &mut o, &dest, &offer, &Shared::new(None)).await.is_err());
        assert!(!dest.parent().unwrap().join("fora.txt").exists());
        std::fs::remove_dir_all(dest).unwrap();
    }

    /// Fluxo completo nos dois sentidos com os atores reais: oferta, espera o
    /// cursor, conexão de dados com PIN, gravação em disco e clipboard final.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn e2e_offer_flows_both_ways() {
        use crate::clipboard::ClipSetter;
        let pin = "424242";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let settings = Settings { enabled: true, max_total: 1 << 30 };
        let (srv_clip, srv_rx) = ClipSetter::test_pair();
        let (cli_clip, cli_rx) = ClipSetter::test_pair();
        let (srv_root, cli_root) = (tmp("srvroot"), tmp("cliroot"));
        let (srv, mut srv_out) =
            Xfer::start(Role::Server, settings.clone(), Shared::new(None), Some(srv_clip), Some(srv_root.clone()), None);
        let (cli, mut cli_out) = Xfer::start(
            Role::Client { addr: "127.0.0.1".into(), port, pin: pin.into() },
            settings,
            Shared::new(None),
            Some(cli_clip),
            Some(cli_root.clone()),
            None,
        );
        // "Servidor de rede" mínimo: aceita conexões de dados e entrega ao ator.
        let srv2 = srv.clone();
        tokio::spawn(async move {
            loop {
                let (sock, _) = listener.accept().await.unwrap();
                let srv = srv2.clone();
                tokio::spawn(async move {
                    let (mut reader, mut writer) = sock.into_split();
                    let (mut sealer, mut opener) = secure::handshake(&mut reader, &mut writer, pin, true).await.unwrap();
                    let hello = Msg::Hello { version: PROTOCOL_VERSION, host: "s".into(), screen: (1, 1), monitors: vec![] };
                    writer.write_all(&sealer.seal(&hello).unwrap()).await.unwrap();
                    if let Msg::DataHello { id, push, random, .. } = opener.read(&mut reader).await.unwrap() {
                        srv.data(id, push, random, DataConn { reader, writer, sealer, opener });
                    }
                });
            }
        });
        // Canal de controle: o que um manda, o outro recebe.
        let (s2, c2) = (srv.clone(), cli.clone());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(m) = srv_out.recv() => c2.peer(m),
                    Some(m) = cli_out.recv() => s2.peer(m),
                }
            }
        });
        let wait_clip = |rx: std::sync::mpsc::Receiver<Remote>| {
            tokio::task::spawn_blocking(move || (rx.recv_timeout(Duration::from_secs(10)).ok(), rx))
        };

        // A) Copiado no servidor (cursor lá) -> cliente baixa só quando o cursor chega.
        let a = tmp("a");
        std::fs::create_dir_all(a.join("docs")).unwrap();
        std::fs::write(a.join("docs/nota.txt"), b"conteudo A").unwrap();
        srv.set_here(true);
        cli.set_here(false);
        srv.local(Content::Files(vec![a.join("docs")]));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(cli_rx.try_recv().is_err(), "não deve baixar antes do cursor chegar");
        // A pasta é apagada ao iniciar e só é criada quando a transferência começa.
        assert!(!cli_root.exists(), "nada no disco antes da hora");
        srv.set_here(false);
        cli.set_here(true);
        let (got, cli_rx) = wait_clip(cli_rx).await.unwrap();
        match got {
            Some(Remote::Files(p)) => {
                assert_eq!(p.len(), 1);
                assert!(p[0].starts_with(&cli_root));
                assert_eq!(std::fs::read(p[0].join("nota.txt")).unwrap(), b"conteudo A");
            }
            _ => panic!("cliente não recebeu os arquivos"),
        }

        // B) Copiado no cliente -> servidor pede (ClipPull) quando o cursor volta.
        let b = tmp("b");
        std::fs::write(b.join("foto.jpg"), vec![9u8; 200_000]).unwrap();
        cli.local(Content::Files(vec![b.join("foto.jpg")]));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(srv_rx.try_recv().is_err());
        cli.set_here(false);
        srv.set_here(true);
        let (got, srv_rx) = wait_clip(srv_rx).await.unwrap();
        match got {
            Some(Remote::Files(p)) => {
                assert_eq!(p.len(), 1);
                assert_eq!(std::fs::metadata(&p[0]).unwrap().len(), 200_000);
            }
            _ => panic!("servidor não recebeu os arquivos"),
        }

        // C) Imagem do servidor -> cliente recebe RGBA.
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(10, 7, image::Rgba([1, 2, 3, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        cli.set_here(false);
        srv.set_here(true);
        srv.local(Content::Image(png));
        tokio::time::sleep(Duration::from_millis(300)).await;
        srv.set_here(false);
        cli.set_here(true);
        let (got, _cli_rx) = wait_clip(cli_rx).await.unwrap();
        match got {
            Some(Remote::Image { w, h, rgba }) => {
                assert_eq!((w, h), (10, 7));
                assert_eq!(&rgba[..4], &[1, 2, 3, 255]);
            }
            _ => panic!("cliente não recebeu a imagem"),
        }

        // D) Copiar texto depois de arquivos cancela a oferta pendente.
        cli.set_here(false);
        srv.set_here(true);
        srv.local(Content::Files(vec![a.join("docs")]));
        tokio::time::sleep(Duration::from_millis(300)).await;
        cli.remote_text();
        srv.local_text();
        srv.set_here(false);
        cli.set_here(true);
        let (got, _) = wait_clip(_cli_rx).await.unwrap();
        // wait_clip espera até 10s; nada deve chegar.
        assert!(got.is_none(), "oferta cancelada não pode chegar");

        drop(srv_rx);
        for d in [a, b, srv_root, cli_root] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// Modo pasta virtual com os atores reais, nos dois sentidos: o clipboard de
    /// quem cola recebe caminhos na pasta virtual logo após a cópia (sem esperar
    /// o cursor) e copiar de lá traz o conteúdo do outro PC.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn e2e_virtual_folder_both_ways() {
        use crate::clipboard::ClipSetter;
        if !Path::new("/dev/fuse").exists() {
            return;
        }
        let pin = "515151";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let settings = Settings { enabled: true, max_total: 1 << 30 };
        let (srv_clip, srv_rx) = ClipSetter::test_pair();
        let (cli_clip, cli_rx) = ClipSetter::test_pair();
        let (srv_mnt, cli_mnt) = (tmp("srvmnt"), tmp("climnt"));
        let (srv, mut srv_out) = Xfer::start(
            Role::Server,
            settings.clone(),
            Shared::new(None),
            Some(srv_clip),
            Some(tmp("srvroot")),
            Some(srv_mnt.clone()),
        );
        let (cli, mut cli_out) = Xfer::start(
            Role::Client { addr: "127.0.0.1".into(), port, pin: pin.into() },
            settings,
            Shared::new(None),
            Some(cli_clip),
            Some(tmp("cliroot")),
            Some(cli_mnt.clone()),
        );
        let srv2 = srv.clone();
        tokio::spawn(async move {
            loop {
                let (sock, _) = listener.accept().await.unwrap();
                let srv = srv2.clone();
                tokio::spawn(async move {
                    let (mut reader, mut writer) = sock.into_split();
                    let (mut sealer, mut opener) = secure::handshake(&mut reader, &mut writer, pin, true).await.unwrap();
                    let hello = Msg::Hello { version: PROTOCOL_VERSION, host: "s".into(), screen: (1, 1), monitors: vec![] };
                    writer.write_all(&sealer.seal(&hello).unwrap()).await.unwrap();
                    if let Msg::DataHello { id, push, random, .. } = opener.read(&mut reader).await.unwrap() {
                        srv.data(id, push, random, DataConn { reader, writer, sealer, opener });
                    }
                });
            }
        });
        let (s2, c2) = (srv.clone(), cli.clone());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(m) = srv_out.recv() => c2.peer(m),
                    Some(m) = cli_out.recv() => s2.peer(m),
                }
            }
        });
        let wait = |rx: std::sync::mpsc::Receiver<Remote>| {
            tokio::task::spawn_blocking(move || (rx.recv_timeout(Duration::from_secs(10)).ok(), rx))
        };
        let copy_out = |paths: Vec<PathBuf>, dest: PathBuf| {
            tokio::task::spawn_blocking(move || {
                std::process::Command::new("cp").arg("-r").args(&paths).arg(&dest).status().unwrap().success()
            })
        };

        // Servidor copia (cursor lá); cliente já tem os arquivos no clipboard.
        srv.set_here(true);
        cli.set_here(false);
        let a = tmp("va");
        std::fs::create_dir_all(a.join("Docs/x")).unwrap();
        std::fs::write(a.join("Docs/x/a.txt"), b"do servidor").unwrap();
        std::fs::write(a.join("Docs/b.bin"), vec![3u8; 3_000_000]).unwrap();
        srv.local(Content::Files(vec![a.join("Docs")]));
        let (got, cli_rx) = wait(cli_rx).await.unwrap();
        let Some(Remote::Files(p)) = got else { panic!("cliente não recebeu caminhos") };
        assert!(p.iter().all(|x| x.starts_with(&cli_mnt)), "{p:?}");
        let dest = tmp("vdest1");
        assert!(copy_out(p, dest.clone()).await.unwrap());
        assert_eq!(std::fs::read(dest.join("Docs/x/a.txt")).unwrap(), b"do servidor");
        assert_eq!(std::fs::read(dest.join("Docs/b.bin")).unwrap(), vec![3u8; 3_000_000]);

        // Cliente copia; servidor recebe caminhos (via ClipPull + conexão do cliente).
        let b = tmp("vb");
        std::fs::write(b.join("relatorio.pdf"), vec![7u8; 1_234_567]).unwrap();
        cli.local(Content::Files(vec![b.join("relatorio.pdf")]));
        let (got, srv_rx) = wait(srv_rx).await.unwrap();
        let Some(Remote::Files(p)) = got else { panic!("servidor não recebeu caminhos") };
        assert!(p.iter().all(|x| x.starts_with(&srv_mnt)));
        let dest2 = tmp("vdest2");
        assert!(copy_out(p, dest2.clone()).await.unwrap());
        assert_eq!(std::fs::read(dest2.join("relatorio.pdf")).unwrap(), vec![7u8; 1_234_567]);

        drop((srv_rx, cli_rx));

        // Outro PC desconectou: some da pasta virtual.
        srv.peer_gone();
        cli.peer_gone();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(std::fs::read_dir(&cli_mnt).unwrap().count(), 0);
        for d in [a, b, dest, dest2] {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}
