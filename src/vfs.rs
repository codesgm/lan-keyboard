//! Linux: pasta virtual (FUSE, só leitura) com os arquivos copiados no outro PC.
//!
//! O clipboard aponta para `~/.cache/lan-keyboard/remote/<oferta>/<itens>`.
//! Ao colar, o gerenciador de arquivos copia de lá para o destino escolhido, e
//! cada leitura vira um pedido ao outro PC: os bytes vão direto do disco do
//! outro PC para a pasta onde você colou. Nada é baixado antes de colar, nada
//! fica guardado aqui, e o progresso aparece na janela de cópia do GNOME Files.
//!
//! Memória: cache de blocos de 256 KiB por oferta, no máximo `MAX_BLOCKS` (8 MiB).

use crate::remote::{MAX_READ, Remote};
use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner,
    MountOption, OpenAccMode, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEntry, ReplyOpen, Request,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::OnceCell;

const TTL: Duration = Duration::from_secs(1);
const BLOCK: u64 = MAX_READ as u64;
/// Blocos à frente pedidos em paralelo (leitura sequencial).
const PREFETCH: u64 = 12;
/// Teto do cache por oferta (blocos de 256 KiB).
const MAX_BLOCKS: usize = 32;

pub fn mount_dir() -> Option<PathBuf> {
    dirs::cache_dir().map(|d| d.join("lan-keyboard").join("remote"))
}

type Block = Arc<OnceCell<Result<Arc<Vec<u8>>, String>>>;

/// Uma oferta montada: conexão + cache.
struct Source {
    remote: Arc<Remote>,
    blocks: Mutex<(HashMap<(u32, u64), Block>, VecDeque<(u32, u64)>)>,
}

impl Source {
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

    async fn read(self: Arc<Self>, rt: tokio::runtime::Handle, entry: u32, size: u64, off: u64, len: u32) -> Result<Vec<u8>, String> {
        if off >= size || len == 0 {
            return Ok(Vec::new());
        }
        let end = (off + len as u64).min(size);
        let (b0, b1) = (off / BLOCK, (end - 1) / BLOCK);
        let last = (size - 1) / BLOCK;
        for b in b1 + 1..=(b1 + PREFETCH).min(last) {
            let _ = self.block(&rt, entry, b);
        }
        let mut out = Vec::with_capacity((end - off) as usize);
        for b in b0..=b1 {
            let cell = self.block(&rt, entry, b);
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

enum Kind {
    Dir(BTreeMap<OsString, u64>),
    File { src: Arc<Source>, entry: u32 },
}

struct Node {
    parent: u64,
    offer: Option<u64>,
    size: u64,
    perm: u16,
    mtime: SystemTime,
    kind: Kind,
}

struct Tree {
    nodes: HashMap<u64, Node>,
    next: u64,
    offers: HashMap<u64, u64>, // oferta -> inode da pasta
}

struct Fs {
    tree: Arc<Mutex<Tree>>,
    rt: tokio::runtime::Handle,
    uid: u32,
    gid: u32,
}

pub struct Vfs {
    tree: Arc<Mutex<Tree>>,
    dir: PathBuf,
    _session: fuser::BackgroundSession,
}

fn unmount_stale(dir: &Path) {
    for bin in ["fusermount3", "fusermount"] {
        if let Ok(st) = std::process::Command::new(bin).arg("-uz").arg(dir).stderr(std::process::Stdio::null()).status() {
            if st.success() {
                log::info!("clipboard: pasta virtual antiga desmontada");
            }
            return;
        }
    }
}

impl Vfs {
    pub fn mount(rt: tokio::runtime::Handle, dir: PathBuf) -> anyhow::Result<Self> {
        unmount_stale(&dir);
        std::fs::create_dir_all(&dir)?;
        let mut root = HashMap::new();
        root.insert(1, Node { parent: 1, offer: None, size: 0, perm: 0o755, mtime: SystemTime::now(), kind: Kind::Dir(BTreeMap::new()) });
        let tree = Arc::new(Mutex::new(Tree { nodes: root, next: 2, offers: HashMap::new() }));
        let fs = Fs { tree: tree.clone(), rt, uid: unsafe { libc::getuid() }, gid: unsafe { libc::getgid() } };
        let mut cfg = Config::default();
        cfg.mount_options = vec![
            MountOption::RO,
            MountOption::NoSuid,
            MountOption::NoDev,
            MountOption::NoExec,
            MountOption::NoAtime,
            MountOption::FSName("lan-keyboard".into()),
        ];
        let session = fuser::spawn_mount(fs, &dir, &cfg)?;
        log::info!("clipboard: pasta virtual em {}", dir.display());
        Ok(Self { tree, dir, _session: session })
    }

    /// Monta a oferta e devolve os caminhos de 1º nível (para o clipboard).
    pub fn add(&self, offer: u64, remote: Remote) -> anyhow::Result<Vec<PathBuf>> {
        let remote = Arc::new(remote);
        let src = Arc::new(Source { remote: remote.clone(), blocks: Mutex::new((HashMap::new(), VecDeque::new())) });
        let mut t = self.tree.lock().unwrap();
        anyhow::ensure!(!t.offers.contains_key(&offer), "oferta já montada");
        let name = OsString::from(format!("{offer:016x}"));
        let top = t.alloc(1, Some(offer), 0, 0o755, SystemTime::now(), Kind::Dir(BTreeMap::new()));
        t.child_insert(1, name.clone(), top);
        t.offers.insert(offer, top);
        let mut tops = Vec::new();
        for (i, e) in remote.entries.iter().enumerate() {
            let mut parent = top;
            let comps: Vec<&OsStr> = e.rel.iter().collect();
            for (depth, c) in comps.iter().enumerate() {
                let last = depth + 1 == comps.len();
                if let Some(id) = t.child(parent, c) {
                    if last && !e.dir {
                        anyhow::bail!("item repetido");
                    }
                    parent = id;
                    continue;
                }
                let mtime = UNIX_EPOCH + Duration::from_secs(e.mtime.max(0) as u64);
                let id = if last && !e.dir {
                    let perm = if e.exec { 0o755 } else { 0o644 };
                    t.alloc(parent, Some(offer), e.size, perm, mtime, Kind::File { src: src.clone(), entry: i as u32 })
                } else {
                    t.alloc(parent, Some(offer), 0, 0o755, mtime, Kind::Dir(BTreeMap::new()))
                };
                t.child_insert(parent, c.to_os_string(), id);
                if depth == 0 {
                    tops.push(self.dir.join(&name).join(c));
                }
                parent = id;
            }
        }
        Ok(tops)
    }

    /// Desmonta a oferta (leituras em andamento recebem erro).
    pub fn remove(&self, offer: u64) {
        let mut t = self.tree.lock().unwrap();
        let Some(top) = t.offers.remove(&offer) else { return };
        if let Some(Node { kind: Kind::Dir(c), .. }) = t.nodes.get_mut(&1) {
            c.retain(|_, v| *v != top);
        }
        t.nodes.retain(|_, n| n.offer != Some(offer));
    }
}

impl Tree {
    fn alloc(&mut self, parent: u64, offer: Option<u64>, size: u64, perm: u16, mtime: SystemTime, kind: Kind) -> u64 {
        let id = self.next;
        self.next += 1;
        self.nodes.insert(id, Node { parent, offer, size, perm, mtime, kind });
        id
    }
    fn child(&self, parent: u64, name: &OsStr) -> Option<u64> {
        match &self.nodes.get(&parent)?.kind {
            Kind::Dir(c) => c.get(name).copied(),
            _ => None,
        }
    }
    fn child_insert(&mut self, parent: u64, name: OsString, id: u64) {
        if let Some(Node { kind: Kind::Dir(c), .. }) = self.nodes.get_mut(&parent) {
            c.insert(name, id);
        }
    }
}

impl Fs {
    fn attr(&self, ino: u64, n: &Node) -> FileAttr {
        let (kind, nlink) = match n.kind {
            Kind::Dir(_) => (FileType::Directory, 2),
            Kind::File { .. } => (FileType::RegularFile, 1),
        };
        FileAttr {
            ino: INodeNo(ino),
            size: n.size,
            blocks: n.size.div_ceil(512),
            atime: n.mtime,
            mtime: n.mtime,
            ctime: n.mtime,
            crtime: n.mtime,
            kind,
            perm: n.perm,
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            flags: 0,
            blksize: BLOCK as u32,
        }
    }
}

impl Filesystem for Fs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let t = self.tree.lock().unwrap();
        match t.child(parent.0, name).and_then(|id| t.nodes.get(&id).map(|n| (id, n))) {
            Some((id, n)) => reply.entry(&TTL, &self.attr(id, n), Generation(0)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let t = self.tree.lock().unwrap();
        match t.nodes.get(&ino.0) {
            Some(n) => reply.attr(&TTL, &self.attr(ino.0, n)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, _fuse_flags_unused: bool, reply: ReplyOpen) {
        if !matches!(flags.acc_mode(), OpenAccMode::O_RDONLY) {
            return reply.error(Errno::EROFS);
        }
        let t = self.tree.lock().unwrap();
        match t.nodes.get(&ino.0).map(|n| &n.kind) {
            Some(Kind::File { .. }) => reply.opened(FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE),
            Some(Kind::Dir(_)) => reply.error(Errno::EISDIR),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let (src, entry, fsize) = {
            let t = self.tree.lock().unwrap();
            match t.nodes.get(&ino.0) {
                Some(Node { kind: Kind::File { src, entry }, size, .. }) => (src.clone(), *entry, *size),
                Some(_) => return reply.error(Errno::EISDIR),
                None => return reply.error(Errno::ENOENT),
            }
        };
        let rt = self.rt.clone();
        self.rt.spawn(async move {
            match src.read(rt, entry, fsize, offset, size).await {
                Ok(d) => reply.data(&d),
                Err(e) => {
                    log::warn!("clipboard: leitura remota falhou: {e}");
                    reply.error(Errno::EIO)
                }
            }
        });
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let t = self.tree.lock().unwrap();
        let Some(n) = t.nodes.get(&ino.0) else { return reply.error(Errno::ENOENT) };
        let Kind::Dir(children) = &n.kind else { return reply.error(Errno::ENOTDIR) };
        let mut all: Vec<(u64, FileType, OsString)> =
            vec![(ino.0, FileType::Directory, ".".into()), (n.parent, FileType::Directory, "..".into())];
        for (name, id) in children {
            let k = match t.nodes.get(id).map(|n| &n.kind) {
                Some(Kind::Dir(_)) => FileType::Directory,
                _ => FileType::RegularFile,
            };
            all.push((*id, k, name.clone()));
        }
        for (i, (id, k, name)) in all.into_iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(id), (i + 1) as u64, k, name) {
                break;
            }
        }
        reply.ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Msg, Offer, OfferKind, PROTOCOL_VERSION};
    use crate::secure;
    use crate::xfer::DataConn;
    use tokio::io::AsyncWriteExt;

    fn tmp(name: &str) -> PathBuf {
        let mut b = [0u8; 8];
        getrandom::fill(&mut b).unwrap();
        let d = std::env::temp_dir().join(format!("lankb-vfs-{name}-{:x}", u64::from_le_bytes(b)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn vm_hwm_kb() -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .unwrap_or_default()
            .lines()
            .find(|l| l.starts_with("VmHWM:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }

    fn mounted(dir: &Path) -> bool {
        std::fs::read_to_string("/proc/self/mounts").unwrap().contains(&format!(" {} ", dir.display()))
    }

    fn same_file(a: &Path, b: &Path) -> bool {
        use std::io::Read;
        let (mut fa, mut fb) = (std::fs::File::open(a).unwrap(), std::fs::File::open(b).unwrap());
        let (mut x, mut y) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
        loop {
            let n = fa.read(&mut x).unwrap();
            let mut m = 0;
            while m < n {
                let k = fb.read(&mut y[m..n]).unwrap();
                if k == 0 {
                    return false;
                }
                m += k;
            }
            if x[..n] != y[..n] {
                return false;
            }
            if n == 0 {
                return fb.read(&mut y).unwrap() == 0;
            }
        }
    }

    /// Pasta virtual de verdade (FUSE): outro "PC" serve por TCP cifrado, `cp` e
    /// `gio copy` (motor do GNOME Files) copiam para o destino. Confere conteúdo,
    /// memória e desmontagem.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fuse_paste_goes_straight_to_destination() {
        if !Path::new("/dev/fuse").exists() {
            eprintln!("sem /dev/fuse; pulando");
            return;
        }
        // Lado que tem os arquivos.
        let src = tmp("src");
        std::fs::create_dir_all(src.join("Projeto/sub dir")).unwrap();
        std::fs::write(src.join("Projeto/sub dir/nota ç.txt"), b"ola mundo").unwrap();
        std::fs::write(src.join("Projeto/vazio.bin"), b"").unwrap();
        let big = src.join("Projeto/grande.bin");
        {
            let mut f = tokio::fs::File::create(&big).await.unwrap();
            let block: Vec<u8> = (0..(1 << 20)).map(|i: u32| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
            let mb: usize = std::env::var("LANKB_TEST_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(300);
            for _ in 0..mb {
                f.write_all(&block).await.unwrap();
            }
            f.write_all(&block[..12345]).await.unwrap(); // tamanho não múltiplo do bloco
            f.flush().await.unwrap();
            f.sync_all().await.unwrap();
        }
        let single = src.join("solto.txt");
        std::fs::write(&single, b"arquivo solto").unwrap();
        let (offer, source) = crate::xfer::test_build(vec![src.join("Projeto"), single.clone()]);
        let offer = Offer { id: 0xabc, ..offer };
        assert_eq!(offer.kind, OfferKind::Files);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (mut reader, mut writer) = sock.into_split();
            let (mut sealer, mut opener) = secure::handshake(&mut reader, &mut writer, "111111", true).await.unwrap();
            let hello = Msg::Hello { version: PROTOCOL_VERSION, host: "s".into(), screen: (1, 1), monitors: vec![] };
            writer.write_all(&sealer.seal(&hello).unwrap()).await.unwrap();
            let _ = opener.read(&mut reader).await.unwrap(); // DataHello
            crate::xfer::test_serve(DataConn { reader, writer, sealer, opener }, source).await.unwrap();
        });

        // Lado que vai colar.
        let before = vm_hwm_kb();
        let conn = crate::xfer::test_connect("127.0.0.1", addr.port(), "111111", offer.id).await.unwrap();
        let remote = crate::remote::open(conn, &offer).await.unwrap();
        let mnt = tmp("mnt");
        let vfs = Vfs::mount(tokio::runtime::Handle::current(), mnt.clone()).unwrap();
        let tops = vfs.add(offer.id, remote).unwrap();
        assert_eq!(tops.len(), 2);
        assert!(mounted(&mnt));

        // Nada foi baixado até agora: só a lista.
        assert!(vm_hwm_kb().saturating_sub(before) < 20 * 1024);

        let dest1 = tmp("dest-cp");
        let dest2 = tmp("dest-gio");
        let (t1, d1, t2, d2) = (tops.clone(), dest1.clone(), tops.clone(), dest2.clone());
        let started = std::time::Instant::now();
        let rss_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let rs = rss_stop.clone();
        let rss_samples = std::thread::spawn(move || {
            let mut v = Vec::new();
            while !rs.load(std::sync::atomic::Ordering::Relaxed) {
                let kb: u64 = std::fs::read_to_string("/proc/self/status").unwrap_or_default().lines()
                    .find(|l| l.starts_with("VmRSS:")).and_then(|l| l.split_whitespace().nth(1)).and_then(|x| x.parse().ok()).unwrap_or(0);
                v.push(kb / 1024);
                std::thread::sleep(Duration::from_millis(250));
            }
            v
        });
        let cp = tokio::task::spawn_blocking(move || {
            let mut c = std::process::Command::new("cp");
            c.arg("-r").args(&t1).arg(&d1);
            c.status().unwrap()
        })
        .await
        .unwrap();
        assert!(cp.success(), "cp falhou");
        let took = started.elapsed();
        rss_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let samples = rss_samples.join().unwrap();
        let step = (samples.len() / 8).max(1);
        println!("RSS (MB) durante a cópia: {:?}", samples.iter().step_by(step).collect::<Vec<_>>());
        // gio copy = g_file_copy, o mesmo que o GNOME Files usa por arquivo.
        let gio = tokio::task::spawn_blocking(move || {
            let files = [t2[0].join("grande.bin"), t2[1].clone()];
            files.iter().all(|f| std::process::Command::new("gio").arg("copy").arg(f).arg(&d2).status().unwrap().success())
        })
        .await
        .unwrap();
        assert!(gio, "gio copy falhou");
        let grew_mb = vm_hwm_kb().saturating_sub(before) / 1024;

        assert!(same_file(&big, &dest1.join("Projeto/grande.bin")), "grande.bin diferente (cp)");
        assert_eq!(std::fs::read(dest1.join("Projeto/sub dir/nota ç.txt")).unwrap(), b"ola mundo");
        assert_eq!(std::fs::metadata(dest1.join("Projeto/vazio.bin")).unwrap().len(), 0);
        assert_eq!(std::fs::read(dest1.join("solto.txt")).unwrap(), b"arquivo solto");
        assert!(same_file(&big, &dest2.join("grande.bin")), "grande.bin diferente (gio)");
        assert_eq!(std::fs::read(dest2.join("solto.txt")).unwrap(), b"arquivo solto");
        // Escrever na pasta virtual é recusado.
        assert!(std::fs::write(tops[1].clone(), b"x").is_err());
        let size_mb = std::fs::metadata(&big).unwrap().len() / (1 << 20);
        let req_mb = crate::remote::REQUESTED.load(std::sync::atomic::Ordering::Relaxed) / (1 << 20);
        println!("cp de {size_mb} MB pela pasta virtual: {:.1}s; memória cresceu {grew_mb} MB; pedidos {req_mb} MB (cp + gio)", took.as_secs_f32());
        // cp e gio leem o arquivo grande uma vez cada: ~2x o tamanho, sem releituras.
        assert!(req_mb <= size_mb * 2 + size_mb / 10 + 4, "releitura demais: {req_mb} MB");
        assert!(grew_mb < 100, "memória cresceu {grew_mb} MB");

        // Remover a oferta: some da pasta.
        vfs.remove(offer.id);
        std::thread::sleep(Duration::from_millis(1500)); // cache de nomes do kernel (TTL)
        assert!(!tops[1].exists());
        drop(vfs);
        assert!(!mounted(&mnt), "não desmontou ao encerrar");
        for d in [src, dest1, dest2, mnt] {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}
