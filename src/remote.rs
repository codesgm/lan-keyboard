// No Windows só o lado que serve é usado (receber ainda baixa antes; ver xfer.rs).
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]
//! Leitura sob demanda dos arquivos copiados no outro PC (modo pasta virtual).
//!
//! - `serve`: quem tem os arquivos manda a lista e responde pedidos de leitura
//!   (`ReadReq` -> `ReadResp`), lendo do disco só o trecho pedido.
//! - `open`: quem vai colar recebe a lista e ganha um `Remote`, que lê trechos
//!   com vários pedidos em voo na mesma conexão.

use crate::protocol::{Chunk, Msg, Offer};
use crate::secure::Sealer;
use crate::xfer::{DataConn, sanitize};
use anyhow::Context as _;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{OnceCell, mpsc, oneshot};

/// Maior trecho por pedido (= bloco do cache).
pub const MAX_READ: u32 = 256 << 10;
pub const BLOCK: u64 = MAX_READ as u64;
/// Blocos à frente pedidos em paralelo (leitura sequencial).
const PREFETCH: u64 = 12;
/// Teto do cache por oferta: 32 blocos de 256 KiB = 8 MiB.
const MAX_BLOCKS: usize = 32;
const REQ_TIMEOUT: Duration = Duration::from_secs(30);
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Quem serve encerra se ninguém pedir nada por esse tempo.
const SERVE_IDLE: Duration = Duration::from_secs(3600);
const OPEN_FILES: usize = 8;

/// Item da lista recebida (caminho já validado).
#[derive(Debug, Clone)]
pub struct Entry {
    pub rel: PathBuf,
    pub dir: bool,
    pub size: u64,
    pub exec: bool,
    pub mtime: i64,
}

/// Item que este PC oferece.
pub struct Item {
    pub rel: String,
    pub abs: PathBuf,
    pub dir: bool,
    pub size: u64,
    pub exec: bool,
    pub mtime: i64,
}

// ------------------------------------------------------------ quem tem os arquivos

pub async fn serve(mut conn: DataConn, items: &[Item]) -> anyhow::Result<()> {
    for it in items {
        let m = Msg::FileEntry { path: it.rel.clone(), dir: it.dir, size: it.size, exec: it.exec, mtime: it.mtime };
        write(&mut conn.writer, &mut conn.sealer, &m).await?;
    }
    write(&mut conn.writer, &mut conn.sealer, &Msg::FileDone).await?;
    let mut files: HashMap<u32, Arc<std::fs::File>> = HashMap::new();
    let mut order: Vec<u32> = Vec::new();
    loop {
        let msg = match tokio::time::timeout(SERVE_IDLE, conn.opener.read(&mut conn.reader)).await {
            Err(_) => return Ok(()),
            Ok(Err(_)) => return Ok(()), // o outro lado fechou
            Ok(Ok(m)) => m,
        };
        let Msg::ReadReq { req, entry, offset, len } = msg else {
            anyhow::bail!("protocolo: esperava ReadReq, veio {msg:?}");
        };
        let reply = match read_item(items, &mut files, &mut order, entry, offset, len).await {
            Ok(data) => Msg::ReadResp { req, data: Chunk(data) },
            Err(e) => {
                log::warn!("clipboard: leitura recusada: {e:#}");
                Msg::ReadErr { req, msg: format!("{e:#}") }
            }
        };
        write(&mut conn.writer, &mut conn.sealer, &reply).await?;
    }
}

async fn read_item(
    items: &[Item],
    files: &mut HashMap<u32, Arc<std::fs::File>>,
    order: &mut Vec<u32>,
    entry: u32,
    offset: u64,
    len: u32,
) -> anyhow::Result<Vec<u8>> {
    let it = items.get(entry as usize).context("item inexistente")?;
    anyhow::ensure!(!it.dir, "item é pasta");
    anyhow::ensure!(len <= MAX_READ, "pedido grande demais");
    if offset >= it.size {
        return Ok(Vec::new());
    }
    // Nunca lê além do tamanho anunciado (o arquivo pode ter crescido).
    let n = (len as u64).min(it.size - offset) as usize;
    let f = match files.get(&entry) {
        Some(f) => f.clone(),
        None => {
            let f = Arc::new(std::fs::File::open(&it.abs).with_context(|| format!("abrir {}", it.abs.display()))?);
            if order.len() >= OPEN_FILES {
                let old = order.remove(0);
                files.remove(&old);
            }
            order.push(entry);
            files.insert(entry, f.clone());
            f
        }
    };
    tokio::task::spawn_blocking(move || {
        let mut buf = vec![0u8; n];
        let mut got = 0;
        while got < n {
            let k = read_at(&f, &mut buf[got..], offset + got as u64)?;
            if k == 0 {
                break;
            }
            got += k;
        }
        buf.truncate(got);
        anyhow::Ok(buf)
    })
    .await?
}

#[cfg(unix)]
fn read_at(f: &std::fs::File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(f, buf, off)
}

#[cfg(windows)]
fn read_at(f: &std::fs::File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(f, buf, off)
}

async fn write(w: &mut tokio::net::tcp::OwnedWriteHalf, s: &mut Sealer, m: &Msg) -> anyhow::Result<()> {
    let frame = s.seal(m)?;
    tokio::time::timeout(REQ_TIMEOUT, w.write_all(&frame)).await.context("timeout de envio")??;
    Ok(())
}

// ------------------------------------------------------------ quem vai colar

/// Testes: total de bytes pedidos (detecta leitura repetida).
#[cfg(test)]
pub static REQUESTED: AtomicU64 = AtomicU64::new(0);

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Vec<u8>, String>>>>>;

pub struct Remote {
    pub entries: Vec<Entry>,
    tx: mpsc::UnboundedSender<Msg>,
    pending: Pending,
    next: AtomicU64,
    dead: Arc<AtomicBool>,
    reader_task: tokio::task::AbortHandle,
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.reader_task.abort();
    }
}

/// Recebe e valida a lista; depois a conexão fica para as leituras.
pub async fn open(mut conn: DataConn, offer: &Offer) -> anyhow::Result<Remote> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut total = 0u64;
    loop {
        let m = tokio::time::timeout(MANIFEST_TIMEOUT, conn.opener.read(&mut conn.reader)).await.context("timeout na lista")??;
        match m {
            Msg::FileEntry { path, dir, size, exec, mtime } => {
                anyhow::ensure!(entries.len() < offer.count as usize, "mais itens que o anunciado");
                let rel = sanitize(&path)?;
                anyhow::ensure!(seen.insert(rel.clone()), "item repetido: {path:?}");
                let size = if dir { 0 } else { size };
                total = total.checked_add(size).context("tamanho inválido")?;
                anyhow::ensure!(total <= offer.total, "mais dados que o anunciado");
                entries.push(Entry { rel, dir, size, exec, mtime });
            }
            Msg::FileDone => break,
            Msg::FileAbort(e) => anyhow::bail!("o outro PC cancelou: {e}"),
            other => anyhow::bail!("protocolo: esperava a lista, veio {other:?}"),
        }
    }
    anyhow::ensure!(!entries.is_empty(), "lista vazia");
    anyhow::ensure!(entries.len() == offer.count as usize && total == offer.total, "lista não bate com a oferta");

    let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
    let dead = Arc::new(AtomicBool::new(false));
    let (tx, mut rx) = mpsc::unbounded_channel::<Msg>();
    let DataConn { mut reader, mut writer, mut sealer, mut opener } = conn;

    let (p2, d2) = (pending.clone(), dead.clone());
    tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if write(&mut writer, &mut sealer, &m).await.is_err() {
                d2.store(true, Ordering::Relaxed);
                fail_all(&p2, "conexão caiu");
                return;
            }
        }
        // Remote foi descartado: fecha o envio (o outro lado encerra).
        let _ = writer.shutdown().await;
    });
    let (p3, d3) = (pending.clone(), dead.clone());
    let reader_task = tokio::spawn(async move {
        loop {
            let m = match opener.read(&mut reader).await {
                Ok(m) => m,
                Err(_) => break,
            };
            let (req, res) = match m {
                Msg::ReadResp { req, data } => (req, Ok(data.0)),
                Msg::ReadErr { req, msg } => (req, Err(msg)),
                _ => break,
            };
            if let Some(tx) = p3.lock().unwrap().remove(&req) {
                let _ = tx.send(res);
            }
        }
        d3.store(true, Ordering::Relaxed);
        fail_all(&p3, "conexão com o outro PC caiu");
    })
    .abort_handle();
    Ok(Remote { entries, tx, pending, next: AtomicU64::new(1), dead, reader_task })
}

fn fail_all(p: &Pending, why: &str) {
    for (_, tx) in p.lock().unwrap().drain() {
        let _ = tx.send(Err(why.to_owned()));
    }
}

impl Remote {
    pub fn alive(&self) -> bool {
        !self.dead.load(Ordering::Relaxed)
    }

    /// Lê até `len` bytes do item `entry` a partir de `offset`.
    pub async fn read(&self, entry: u32, offset: u64, len: u32) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(self.alive(), "conexão com o outro PC caiu");
        let e = self.entries.get(entry as usize).context("item inexistente")?;
        let want = (len.min(MAX_READ) as u64).min(e.size.saturating_sub(offset)) as u32;
        if want == 0 {
            return Ok(Vec::new());
        }
        #[cfg(test)]
        REQUESTED.fetch_add(want as u64, Ordering::Relaxed);
        let req = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(req, tx);
        if self.tx.send(Msg::ReadReq { req, entry, offset, len: want }).is_err() {
            self.pending.lock().unwrap().remove(&req);
            anyhow::bail!("conexão com o outro PC caiu");
        }
        let res = match tokio::time::timeout(REQ_TIMEOUT, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err("conexão encerrada".into()),
            Err(_) => {
                self.pending.lock().unwrap().remove(&req);
                Err("o outro PC não respondeu".into())
            }
        };
        let data = res.map_err(|e| anyhow::anyhow!(e))?;
        anyhow::ensure!(data.len() <= want as usize, "resposta maior que o pedido");
        Ok(data)
    }
}

// ------------------------------------------------------------ cache de leitura

type Block = Arc<OnceCell<Result<Arc<Vec<u8>>, String>>>;

/// Uma oferta montada: conexão + cache.
pub struct Reader {
    pub remote: Arc<Remote>,
    blocks: Mutex<(HashMap<(u32, u64), Block>, VecDeque<(u32, u64)>)>,
}

impl Reader {
    pub fn new(remote: Remote) -> Arc<Self> {
        Arc::new(Self { remote: Arc::new(remote), blocks: Mutex::new((HashMap::new(), VecDeque::new())) })
    }

    fn block(self: &Arc<Self>, rt: &tokio::runtime::Handle, entry: u32, b: u64) -> Block {
        let mut g = self.blocks.lock().unwrap();
        if let Some(c) = g.0.get(&(entry, b)) {
            return c.clone();
        }
        let cell: Block = Arc::new(OnceCell::new());
        g.0.insert((entry, b), cell.clone());
        g.1.push_back((entry, b));
        while g.1.len() > MAX_BLOCKS {
            if let Some(k) = g.1.pop_front() {
                g.0.remove(&k);
            }
        }
        drop(g);
        // Busca já (prefetch); quem precisar espera a mesma célula.
        let (me, c) = (self.clone(), cell.clone());
        rt.spawn(async move {
            let _ = me.fill(&c, entry, b).await;
        });
        cell
    }

    /// Preenche o bloco (ou espera quem já está preenchendo).
    async fn fill(&self, c: &Block, entry: u32, b: u64) -> Result<Arc<Vec<u8>>, String> {
        let r = c
            .get_or_init(|| async {
                self.remote.read(entry, b * BLOCK, BLOCK as u32).await.map(Arc::new).map_err(|e| format!("{e:#}"))
            })
            .await
            .clone();
        if r.is_err() {
            // Erro não fica em cache: a próxima leitura tenta de novo.
            let mut g = self.blocks.lock().unwrap();
            if g.0.get(&(entry, b)).is_some_and(|x| Arc::ptr_eq(x, c)) {
                g.0.remove(&(entry, b));
            }
        }
        r
    }

    /// Lê `len` bytes do item a partir de `off`, pedindo os próximos blocos em paralelo.
    pub async fn read(self: &Arc<Self>, rt: &tokio::runtime::Handle, entry: u32, size: u64, off: u64, len: u32) -> Result<Vec<u8>, String> {
        if off >= size || len == 0 {
            return Ok(Vec::new());
        }
        let end = (off + len as u64).min(size);
        let (b0, b1) = (off / BLOCK, (end - 1) / BLOCK);
        let last = (size - 1) / BLOCK;
        for b in b1 + 1..=(b1 + PREFETCH).min(last) {
            let _ = self.block(rt, entry, b);
        }
        let mut out = Vec::with_capacity((end - off) as usize);
        for b in b0..=b1 {
            let cell = self.block(rt, entry, b);
            let data = self.fill(&cell, entry, b).await?;
            let start = if b == b0 { (off - b * BLOCK) as usize } else { 0 };
            let stop = if b == b1 { (end - b * BLOCK) as usize } else { BLOCK as usize };
            let stop = stop.min(data.len());
            if start >= stop {
                break; // arquivo menor que o anunciado
            }
            out.extend_from_slice(&data[start..stop]);
            if stop < BLOCK as usize && b < b1 {
                break;
            }
        }
        Ok(out)
    }
}

