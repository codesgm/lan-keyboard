//! Injeção no Linux via portal RemoteDesktop + libei (GNOME/KDE no Wayland).
//! Eventos vão direto ao compositor (sem kernel/uinput/libinput).
//! Só este app ganha permissão (o GNOME pergunta uma vez); sem udev nem grupos.
//! A permissão fica salva num token em `~/.config/lan-keyboard/remote-desktop.token`.

use crate::client::Injector;
use crate::config::{Config, Side};
use crate::keymap;
use crate::protocol::Button;
use anyhow::Context as _;
use ashpd::desktop::remote_desktop::{DeviceType, RemoteDesktop, SelectDevicesOptions};
use ashpd::desktop::{CreateSessionOptions, PersistMode};
use futures_util::StreamExt;
use reis::ei;
use reis::event::{DeviceCapability, EiEvent};
use std::os::unix::net::UnixStream;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

enum Cmd {
    Abs(f32, f32),
    Button(u32, bool),
    Scroll(i32, i32),
    Key(u32, bool),
}

/// Desktop lógico (união das regiões do ponteiro absoluto).
#[derive(Clone, Copy, Debug)]
struct Area {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

pub struct PortalInjector {
    tx: mpsc::UnboundedSender<Cmd>,
    area: Area,
    x: i32,
    y: i32,
}

fn token_path() -> std::path::PathBuf {
    Config::path().with_file_name("remote-desktop.token")
}

impl PortalInjector {
    /// Bloqueia até o portal liberar (o usuário pode ter que clicar "Permitir").
    pub async fn start() -> anyhow::Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = oneshot::channel::<anyhow::Result<Area>>();
        std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => return drop(ready_tx.send(Err(e.into()))),
            };
            rt.block_on(async move {
                let mut ready = Some(ready_tx);
                if let Err(e) = run(rx, &mut ready).await {
                    match ready.take() {
                        Some(r) => drop(r.send(Err(e))),
                        None => log::warn!("libei encerrou: {e:#}"),
                    }
                }
            });
        });
        // Tempo p/ o usuário responder ao diálogo do GNOME.
        let area = tokio::time::timeout(Duration::from_secs(120), ready_rx)
            .await
            .context("sem resposta ao pedido de permissão de controle remoto")?
            .map_err(|_| anyhow::anyhow!("thread do portal morreu"))??;
        log::info!("controle remoto via portal pronto, desktop {area:?}");
        Ok(Self { tx, area, x: area.w / 2, y: area.h / 2 })
    }

    fn emit_pos(&self) {
        let _ = self.tx.send(Cmd::Abs((self.area.x + self.x) as f32, (self.area.y + self.y) as f32));
    }
}

async fn run(
    mut cmds: mpsc::UnboundedReceiver<Cmd>,
    ready: &mut Option<oneshot::Sender<anyhow::Result<Area>>>,
) -> anyhow::Result<()> {
    // Conexão própria (ver capture_linux.rs).
    let conn = ashpd::zbus::Connection::session().await.context("sem D-Bus")?;
    let rd = RemoteDesktop::with_connection(conn).await.context("portal RemoteDesktop indisponível")?;
    let session = rd.create_session(CreateSessionOptions::default()).await?;
    // Sempre fecha a sessão, mesmo com erro (não deixa o GNOME "controlado").
    let r = body(&rd, &session, &mut cmds, ready).await;
    match tokio::time::timeout(Duration::from_secs(1), session.close()).await {
        Ok(Ok(())) => log::info!("sessão de controle remoto encerrada"),
        Ok(Err(e)) => log::warn!("falha ao fechar controle remoto: {e}"),
        Err(_) => log::warn!("timeout ao fechar controle remoto"),
    }
    r
}

async fn body(
    rd: &RemoteDesktop,
    session: &ashpd::desktop::Session<RemoteDesktop>,
    cmds: &mut mpsc::UnboundedReceiver<Cmd>,
    ready: &mut Option<oneshot::Sender<anyhow::Result<Area>>>,
) -> anyhow::Result<()> {
    let token = std::fs::read_to_string(token_path()).ok();
    rd.select_devices(
        session,
        SelectDevicesOptions::default()
            .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
            .set_persist_mode(PersistMode::ExplicitlyRevoked)
            .set_restore_token(token.as_deref().map(str::trim)),
    )
    .await?;
    let started = rd
        .start(session, None, Default::default())
        .await?
        .response()
        .context("permissão de controle remoto negada")?;
    if let Some(t) = started.restore_token() {
        let _ = std::fs::create_dir_all(token_path().parent().unwrap());
        let _ = std::fs::write(token_path(), t);
    }

    let fd = rd.connect_to_eis(session, Default::default()).await?;
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(true)?;
    let context = ei::Context::new(stream)?;
    let (conn, mut events) = context
        .handshake_tokio("lan-keyboard", ei::handshake::ContextType::Sender)
        .await
        .context("handshake libei falhou")?;

    let mut devices: Vec<reis::event::Device> = Vec::new();
    let mut sequence = 1u32;
    let wait_ready = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(wait_ready);

    let find = |devs: &[reis::event::Device], cap: DeviceCapability| devs.iter().find(|d| d.has_capability(cap)).cloned();
    let try_ready = |devs: &[reis::event::Device], ready: &mut Option<oneshot::Sender<anyhow::Result<Area>>>| {
        if ready.is_none() {
            return;
        }
        let Some(abs) = find(devs, DeviceCapability::PointerAbsolute) else { return };
        if find(devs, DeviceCapability::Keyboard).is_none() || abs.regions().is_empty() {
            return;
        }
        let rs = abs.regions();
        let x0 = rs.iter().map(|r| r.x as i32).min().unwrap();
        let y0 = rs.iter().map(|r| r.y as i32).min().unwrap();
        let x1 = rs.iter().map(|r| (r.x + r.width) as i32).max().unwrap();
        let y1 = rs.iter().map(|r| (r.y + r.height) as i32).max().unwrap();
        let _ = ready.take().unwrap().send(Ok(Area { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }));
    };

    loop {
        tokio::select! {
            ev = events.next() => {
                let ev = match ev {
                    Some(Ok(ev)) => ev,
                    Some(Err(e)) => anyhow::bail!("libei: {e}"),
                    None => anyhow::bail!("libei desconectou"),
                };
                match ev {
                    EiEvent::SeatAdded(s) => {
                        s.seat.bind_capabilities(
                            DeviceCapability::Pointer
                                | DeviceCapability::PointerAbsolute
                                | DeviceCapability::Keyboard
                                | DeviceCapability::Scroll
                                | DeviceCapability::Button,
                        );
                        let _ = context.flush();
                    }
                    EiEvent::DeviceAdded(d) => {
                        log::debug!("libei: dispositivo {:?} regiões {:?}", d.device.name(), d.device.regions());
                        devices.push(d.device);
                    }
                    EiEvent::DeviceRemoved(d) => devices.retain(|x| x.device() != d.device.device()),
                    EiEvent::DeviceResumed(d) => {
                        d.device.device().start_emulating(d.serial, sequence);
                        sequence += 1;
                        let _ = context.flush();
                        try_ready(&devices, ready);
                    }
                    EiEvent::Disconnected(_) => anyhow::bail!("GNOME encerrou o controle remoto"),
                    _ => {}
                }
            }
            _ = &mut wait_ready, if ready.is_some() => {
                anyhow::bail!("GNOME não entregou teclado/mouse virtuais (libei)");
            }
            cmd = cmds.recv() => {
                let Some(cmd) = cmd else { return Ok(()) };
                let dev = match &cmd {
                    Cmd::Abs(..) => find(&devices, DeviceCapability::PointerAbsolute),
                    Cmd::Button(..) => find(&devices, DeviceCapability::Button),
                    Cmd::Scroll(..) => find(&devices, DeviceCapability::Scroll),
                    Cmd::Key(..) => find(&devices, DeviceCapability::Keyboard),
                };
                let Some(dev) = dev else { continue };
                match cmd {
                    Cmd::Abs(x, y) => {
                        if let Some(p) = dev.interface::<ei::PointerAbsolute>() { p.motion_absolute(x, y); }
                    }
                    Cmd::Button(code, down) => {
                        let st = if down { ei::button::ButtonState::Press } else { ei::button::ButtonState::Released };
                        if let Some(b) = dev.interface::<ei::Button>() { b.button(code, st); }
                    }
                    Cmd::Scroll(dx, dy) => {
                        if let Some(s) = dev.interface::<ei::Scroll>() { s.scroll_discrete(dx, dy); }
                    }
                    Cmd::Key(code, down) => {
                        let st = if down { ei::keyboard::KeyState::Press } else { ei::keyboard::KeyState::Released };
                        if let Some(k) = dev.interface::<ei::Keyboard>() { k.key(code, st); }
                    }
                }
                dev.device().frame(conn.serial(), now_us());
                if let Err(e) = context.flush() {
                    anyhow::bail!("libei flush: {e}");
                }
            }
        }
    }
}

fn now_us() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1_000
}

impl Injector for PortalInjector {
    fn healthy(&self) -> bool {
        !self.tx.is_closed()
    }

    fn screen(&self) -> (u32, u32) {
        (self.area.w as u32, self.area.h as u32)
    }

    fn warp_to_edge(&mut self, edge: Side, pos: f32) {
        let pos = pos.clamp(0.0, 1.0);
        let (w, h) = (self.area.w, self.area.h);
        let ax = (pos * (w - 1) as f32) as i32;
        let ay = (pos * (h - 1) as f32) as i32;
        (self.x, self.y) = match edge {
            Side::Bottom => (ax, h - 3),
            Side::Top => (ax, 2),
            Side::Left => (2, ay),
            Side::Right => (w - 3, ay),
        };
        self.emit_pos();
    }

    fn move_rel(&mut self, dx: i32, dy: i32, exit: Side) -> Option<f32> {
        let (w, h) = (self.area.w, self.area.h);
        let (nx, ny) = (self.x + dx, self.y + dy);
        let fx = self.x as f32 / w as f32;
        let fy = self.y as f32 / h as f32;
        let out = match exit {
            Side::Bottom => (ny > h - 1).then_some(fx),
            Side::Top => (ny < 0).then_some(fx),
            Side::Right => (nx > w - 1).then_some(fy),
            Side::Left => (nx < 0).then_some(fy),
        };
        if out.is_some() {
            return out;
        }
        self.x = nx.clamp(0, w - 1);
        self.y = ny.clamp(0, h - 1);
        self.emit_pos();
        None
    }

    fn button(&mut self, b: Button, down: bool) {
        let code = match b {
            Button::Left => 0x110,
            Button::Right => 0x111,
            Button::Middle => 0x112,
            Button::Back => 0x113,
            Button::Forward => 0x114,
        };
        let _ = self.tx.send(Cmd::Button(code, down));
    }

    fn scroll(&mut self, dx: i32, dy: i32) {
        // libei: 120 = 1 clique, y>0 = p/ baixo (igual ao protocolo).
        if dx != 0 || dy != 0 {
            let _ = self.tx.send(Cmd::Scroll(dx, dy));
        }
    }

    fn key(&mut self, hid: u16, down: bool) {
        if let Some(code) = keymap::hid_to_evdev(hid) {
            let _ = self.tx.send(Cmd::Key(code as u32, down));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Manual: `cargo test --release portal -- --ignored --nocapture` (clicar "Permitir").
    /// Gira o cursor em círculo 8s a `LANKB_HZ` (padrão 1000) eventos/s.
    #[tokio::test]
    #[ignore]
    async fn portal_circles() {
        let mut inj = PortalInjector::start().await.unwrap();
        let hz: u64 = std::env::var("LANKB_HZ").ok().and_then(|s| s.parse().ok()).unwrap_or(1000);
        println!("READY {:?}", inj.screen());
        let t0 = std::time::Instant::now();
        let mut a: f64 = 0.0;
        let mut acc = (0.0f64, 0.0f64);
        while t0.elapsed() < Duration::from_secs(8) {
            a += 6.0 / hz as f64;
            acc.0 += -a.sin() * 1800.0 / hz as f64;
            acc.1 += a.cos() * 1800.0 / hz as f64;
            let (dx, dy) = (acc.0.trunc(), acc.1.trunc());
            acc.0 -= dx;
            acc.1 -= dy;
            inj.move_rel(dx as i32, dy as i32, Side::Top);
            tokio::time::sleep(Duration::from_micros(1_000_000 / hz)).await;
        }
        println!("DONE");
    }
}

#[cfg(test)]
mod conn_tests {
    use super::*;

    fn in_fresh_runtime<F: std::future::Future<Output = bool> + Send + 'static>(f: impl FnOnce() -> F + Send + 'static) -> bool {
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async { tokio::time::timeout(Duration::from_secs(5), f()).await.unwrap_or(false) })
        })
        .join()
        .unwrap()
    }

    /// Reproduz o bug: a conexão global do ashpd morre com o 1º runtime.
    #[test]
    #[ignore]
    fn global_connection_dies_with_first_runtime() {
        let call = || async { RemoteDesktop::new().await.unwrap().available_device_types().await.is_ok() };
        assert!(in_fresh_runtime(call), "1ª chamada");
        assert!(!in_fresh_runtime(call), "2ª chamada deveria travar (bug confirmado)");
    }

    /// Com conexão própria por sessão, funciona em runtimes seguidos.
    #[test]
    fn own_connection_survives_new_runtimes() {
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
            return;
        }
        let call = || async {
            let c = ashpd::zbus::Connection::session().await.unwrap();
            RemoteDesktop::with_connection(c).await.unwrap().available_device_types().await.is_ok()
        };
        for i in 0..3 {
            assert!(in_fresh_runtime(call), "chamada {i} travou");
        }
    }
}
