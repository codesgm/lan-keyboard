//! Roda servidor/cliente numa thread com runtime tokio. GUI lê `Shared`.

use crate::config::{Config, Role};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use tokio::sync::oneshot;

#[derive(Default)]
pub struct SharedState {
    pub status: String,
    pub local_size: Option<(u32, u32)>,
    pub remote_size: Option<(u32, u32)>,
    pub remote_monitors: Option<Vec<crate::monitors::Monitor>>,
    /// Nome do outro PC enquanto conectado.
    pub peer: Option<String>,
    /// Transferência de arquivos em andamento.
    pub transfer: Option<TransferInfo>,
    /// Último aviso sobre arquivos do clipboard.
    pub transfer_note: Option<String>,
}

#[derive(Clone, Debug)]
pub struct TransferInfo {
    pub sending: bool,
    pub label: String,
    pub done: u64,
    pub total: u64,
    pub started: std::time::Instant,
}

impl TransferInfo {
    pub fn fraction(&self) -> f32 {
        if self.total == 0 { 1.0 } else { (self.done as f64 / self.total as f64).clamp(0.0, 1.0) as f32 }
    }

    /// Bytes/s médios desde o início.
    pub fn speed(&self) -> f64 {
        let s = self.started.elapsed().as_secs_f64();
        if s < 0.3 { 0.0 } else { self.done as f64 / s }
    }

    /// Tempo restante estimado, em segundos.
    pub fn eta(&self) -> Option<u64> {
        let v = self.speed();
        (v > 0.0).then(|| (self.total.saturating_sub(self.done) as f64 / v).ceil() as u64)
    }
}

#[derive(Clone)]
pub struct Shared {
    inner: Arc<Mutex<SharedState>>,
    ctx: Option<eframe::egui::Context>,
}

impl Shared {
    pub fn new(ctx: Option<eframe::egui::Context>) -> Self {
        Self { inner: Default::default(), ctx }
    }

    pub fn update(&self, f: impl FnOnce(&mut SharedState)) {
        f(&mut self.inner.lock().unwrap());
        if let Some(ctx) = &self.ctx {
            ctx.request_repaint();
        }
    }

    pub fn status(&self, s: impl Into<String>) {
        let s = s.into();
        log::info!("{s}");
        self.update(|st| st.status = s);
    }

    pub fn read<R>(&self, f: impl FnOnce(&SharedState) -> R) -> R {
        f(&self.inner.lock().unwrap())
    }
}

/// Sem GUI (autostart / teste). Bloqueia até erro ou Ctrl+C.
pub fn run_headless(cfg: Config) -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    rt.block_on(async {
        tokio::select! {
            r = run(cfg, Shared::new(None)) => r,
            _ = tokio::signal::ctrl_c() => Ok(()),
        }
    })
}

pub struct Worker {
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn start(cfg: Config, shared: Shared) -> Self {
        let (tx, rx) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
                Ok(rt) => rt,
                Err(e) => return shared.status(format!("Erro runtime: {e}")),
            };
            rt.block_on(async {
                let res = tokio::select! {
                    r = run(cfg, shared.clone()) => r,
                    _ = rx => Ok(()),
                };
                shared.update(|s| {
                    s.peer = None;
                    s.transfer = None;
                });
                match res {
                    Ok(()) => shared.status("Parado"),
                    Err(e) => shared.status(format!("Erro: {e:#}")),
                }
            });
            // Drop do runtime cancela tasks e fecha sessão do portal (libera captura).
            rt.shutdown_timeout(std::time::Duration::from_secs(1));
        });
        Self { stop: Some(tx), thread: Some(thread) }
    }

    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

async fn run(cfg: Config, shared: Shared) -> anyhow::Result<()> {
    match cfg.role {
        Role::Server => loop {
            // Depois de suspender/bloquear, o GNOME derruba a captura: recria sozinho.
            let e = match crate::server::run(cfg.clone(), shared.clone()).await {
                Ok(()) => return Ok(()),
                Err(e) => e,
            };
            if is_fatal(&e) {
                return Err(e);
            }
            shared.update(|s| s.peer = None);
            shared.status(format!("Captura caiu ({e:#}). Reiniciando em 3s…"));
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        },
        Role::Client => crate::client::run(cfg, shared).await,
    }
}

/// Erros que não melhoram tentando de novo: usuário recusou a permissão,
/// não respondeu, PIN inválido ou porta ocupada.
pub fn is_fatal(e: &anyhow::Error) -> bool {
    #[cfg(target_os = "linux")]
    if e.chain().any(|c| {
        matches!(
            c.downcast_ref::<ashpd::Error>(),
            Some(ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled))
        )
    }) {
        return true;
    }
    let s = format!("{e:#}");
    ["negada", "sem resposta ao pedido", "PIN precisa", "ocupada"].iter().any(|k| s.contains(k))
}
