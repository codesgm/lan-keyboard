mod layout;
mod theme;

use crate::config::{Config, Role};
use crate::worker::{Shared, Worker};
use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, RichText, Sense, Stroke, vec2};
use std::time::{Duration, Instant};
use theme::*;

#[derive(PartialEq, Eq, Clone, Copy)]
enum Tab {
    Connection,
    Layout,
    Settings,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Kind {
    Off,
    Waiting,
    Ok,
    Err,
}

impl Kind {
    fn color(self) -> Color32 {
        match self {
            Kind::Off => MUTED,
            Kind::Waiting => AMBER,
            Kind::Ok => GREEN,
            Kind::Err => RED,
        }
    }
}

const SAVE_DELAY: Duration = Duration::from_millis(500);

pub struct App {
    cfg: Config,
    saved: Config,
    /// Config com que o worker foi iniciado (p/ avisar "reinicie p/ aplicar").
    running_cfg: Option<Config>,
    dirty_since: Option<Instant>,
    tab: Tab,
    worker: Option<Worker>,
    shared: Shared,
    status: String,
    peer: Option<String>,
    logo: Option<egui::TextureHandle>,
    local_ip: Option<String>,
    local_monitors: Vec<crate::monitors::Monitor>,
    copied_at: Option<Instant>,
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    frames: u32,
    update: std::sync::Arc<std::sync::Mutex<UpdateState>>,
    update_done: Option<std::sync::mpsc::Receiver<std::path::PathBuf>>,
    title: String,
}

impl App {
    pub fn new(mut cfg: Config, ctx: egui::Context) -> Self {
        let ctx_for_update = ctx.clone();
        let local_monitors = crate::monitors::detect();
        if !local_monitors.is_empty() {
            cfg.local_size = crate::monitors::bounds(&local_monitors);
        }
        theme::apply(&ctx);
        let logo = eframe::icon_data::from_png_bytes(include_bytes!("../../assets/icon.png")).ok().map(|i| {
            let img = egui::ColorImage::from_rgba_unmultiplied([i.width as usize, i.height as usize], &i.rgba);
            ctx.load_texture("logo", img, egui::TextureOptions::LINEAR)
        });
        Self {
            saved: cfg.clone(),
            cfg,
            running_cfg: None,
            dirty_since: None,
            tab: Tab::Connection,
            worker: None,
            shared: Shared::new(Some(ctx)),
            status: "Parado".into(),
            peer: None,
            logo,
            local_ip: local_ip(),
            local_monitors,
            copied_at: None,
            frames: 0,
            update: start_update_check(ctx_for_update),
            update_done: None,
            title: "lan-keyboard".into(),
        }
    }

    fn running(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| !w.is_finished())
    }

    fn kind(&self) -> Kind {
        if !self.running() {
            if self.status.starts_with("Erro") || self.status.contains("incorreto") { Kind::Err } else { Kind::Off }
        } else if self.peer.is_some() {
            Kind::Ok
        } else {
            Kind::Waiting
        }
    }

    fn short_status(&self) -> String {
        match self.kind() {
            Kind::Off => "Parado".into(),
            Kind::Err => "Erro".into(),
            Kind::Ok => format!("Conectado · {}", self.peer.as_deref().unwrap_or("")),
            Kind::Waiting if self.cfg.role == Role::Server => "Aguardando".into(),
            Kind::Waiting => "Conectando".into(),
        }
    }

    /// Título da janela (aparece na barra de tarefas) com o progresso.
    fn update_title(&mut self, ctx: &egui::Context) {
        let t = self.shared.read(|s| s.transfer.clone());
        let title = match &t {
            Some(t) => format!("{} {:.0}% · lan-keyboard", if t.sending { "⬆" } else { "⬇" }, t.fraction() * 100.0),
            None => "lan-keyboard".to_string(),
        };
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
        if t.is_some() {
            // Velocidade e tempo restante mudam mesmo sem evento novo.
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn start(&mut self) {
        self.save_now();
        self.shared.update(|s| s.status = "Iniciando…".into());
        self.running_cfg = Some(self.cfg.clone());
        self.worker = Some(Worker::start(self.cfg.clone(), self.shared.clone()));
    }

    fn stop(&mut self) {
        self.worker = None; // drop para e espera a thread
        self.running_cfg = None;
    }

    fn save_now(&mut self) {
        if let Err(e) = self.cfg.save() {
            self.shared.update(|s| s.status = format!("Erro ao salvar config: {e}"));
        }
        self.saved = self.cfg.clone();
        self.dirty_since = None;
    }

    /// Salva sozinho 0,5s depois da última mudança.
    fn autosave(&mut self, ctx: &egui::Context) {
        if self.cfg == self.saved {
            self.dirty_since = None;
            return;
        }
        let since = *self.dirty_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= SAVE_DELAY {
            self.save_now();
        } else {
            ctx.request_repaint_after(SAVE_DELAY);
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(18.0);
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            if let Some(logo) = &self.logo {
                ui.add(egui::Image::new(logo).fit_to_exact_size(vec2(34.0, 34.0)));
            }
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(RichText::new("lan-keyboard").size(16.0).strong());
                ui.label(RichText::new(format!("v{}", env!("CARGO_PKG_VERSION"))).small().color(MUTED));
            });
        });
        ui.add_space(22.0);
        for (tab, icon, label) in [
            (Tab::Connection, "🔌", "Conexão"),
            (Tab::Layout, "🖥", "Telas"),
            (Tab::Settings, "⚙", "Ajustes"),
        ] {
            if nav_item(ui, self.tab == tab, icon, label).clicked() {
                self.tab = tab;
            }
        }
        ui.add_space(14.0);
        self.sidebar_transfer(ui);
        self.sidebar_update(ui);
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.add_space(16.0);
            status_pill(ui, self.kind().color(), &self.short_status());
        });
    }

    fn restart_banner(&mut self, ui: &mut egui::Ui) {
        let pending = self.running() && self.running_cfg.as_ref().is_some_and(|c| !same_runtime(c, &self.cfg));
        if !pending {
            return;
        }
        Frame::new()
            .fill(AMBER.gamma_multiply(0.12))
            .stroke(Stroke::new(1.0, AMBER.gamma_multiply(0.5)))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("⚠").color(AMBER).size(16.0));
                    ui.label(RichText::new("Há mudanças que só valem depois de reiniciar.").color(AMBER));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Reiniciar agora").clicked() {
                            self.stop();
                            self.start();
                        }
                    });
                });
            });
        ui.add_space(6.0);
    }

    fn connection_page(&mut self, ui: &mut egui::Ui) {
        page_header(ui, "Conexão", "Escolha o papel deste PC e conecte ao outro.");
        self.transfer_card(ui);
        let editable = !self.running();
        let w = (ui.available_width() - 12.0) / 2.0;
        ui.add_enabled_ui(editable, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                if choice_card(ui, self.cfg.role == Role::Server, "⌨", "Servidor", "O teclado e o mouse estão ligados neste PC.", w).clicked() {
                    self.cfg.role = Role::Server;
                }
                if choice_card(ui, self.cfg.role == Role::Client, "🖥", "Cliente", "Este PC é controlado pelo teclado do outro.", w).clicked() {
                    self.cfg.role = Role::Client;
                }
            });
        });
        ui.add_space(4.0);

        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add_enabled_ui(editable, |ui| {
                ui.columns(2, |cols| {
                    let ui = &mut cols[0];
                    if self.cfg.role == Role::Client {
                        section(ui, "Endereço do servidor");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.server_addr)
                                .hint_text("ex.: 192.168.1.10")
                                .margin(Margin::symmetric(10, 8))
                                .desired_width(f32::INFINITY),
                        );
                    } else {
                        section(ui, "Endereço deste PC");
                        let ip = self.local_ip.clone().unwrap_or_else(|| "desconhecido".into());
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&ip).monospace().size(17.0).strong());
                            if ui.small_button("📋").on_hover_text("Copiar").clicked() {
                                ui.ctx().copy_text(ip.clone());
                                self.copied_at = Some(Instant::now());
                            }
                        });
                        ui.label(RichText::new("Digite este IP no outro PC.").small().color(MUTED));
                    }
                    let ui = &mut cols[1];
                    section(ui, "Porta");
                    ui.add(egui::DragValue::new(&mut self.cfg.port).range(1024..=65535).speed(0.0));
                });
            });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);

            section(ui, "PIN de pareamento");
            // Campo e botões na mesma linha, com a mesma altura.
            let h = 46.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.add_enabled(
                    editable,
                    egui::TextEdit::singleline(&mut self.cfg.pin)
                        .font(egui::FontId::monospace(26.0))
                        .char_limit(12)
                        .margin(Margin::symmetric(14, 6))
                        .min_size(vec2(0.0, h))
                        .desired_width(190.0),
                );
                let btn = |t: &str| egui::Button::new(t).min_size(vec2(0.0, h));
                if ui.add(btn("📋  Copiar")).on_hover_text("Copiar PIN").clicked() {
                    ui.ctx().copy_text(self.cfg.pin.clone());
                    self.copied_at = Some(Instant::now());
                }
                let novo = ui.add_enabled(editable, btn("🔄  Gerar novo"));
                let novo = if editable { novo.on_hover_text("Sorteia um PIN novo") } else { novo.on_disabled_hover_text("Pare para trocar o PIN") };
                if novo.clicked() {
                    self.cfg.pin = crate::secure::random_pin();
                }
            });
            let hint = if self.copied_at.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
                ui.ctx().request_repaint_after(Duration::from_millis(300));
                RichText::new("✔ Copiado").small().color(GREEN)
            } else {
                RichText::new("Use o mesmo PIN nos dois PCs. Ele nunca é enviado pela rede.").small().color(MUTED)
            };
            ui.label(hint);
        });

        ui.add_space(4.0);
        let full = ui.available_width();
        if self.running() {
            if primary_button(ui, "■  Parar", Color32::from_rgb(190, 50, 50), full).clicked() {
                self.stop();
            }
        } else if primary_button(ui, "▶  Iniciar", ACCENT, full).clicked() {
            self.start();
        }
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            let k = self.kind();
            let (r, _) = ui.allocate_exact_size(vec2(8.0, 18.0), Sense::hover());
            ui.painter().circle_filled(r.center(), 4.0, k.color());
            ui.label(RichText::new(&self.status).color(if k == Kind::Err { RED } else { MUTED }));
        });
    }

    fn transfer_card(&mut self, ui: &mut egui::Ui) {
        let (t, note) = self.shared.read(|s| (s.transfer.clone(), s.transfer_note.clone()));
        if let Some(t) = t {
            card().inner_margin(Margin::symmetric(16, 12)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let verb = if t.sending { "Enviando" } else { "Recebendo" };
                ui.horizontal(|ui| {
                    ui.label(RichText::new(if t.sending { "⬆" } else { "⬇" }).color(ACCENT).size(16.0));
                    ui.label(RichText::new(format!("{verb} {}", t.label)).strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(format!("{:.0}%", t.fraction() * 100.0)).strong());
                    });
                });
                ui.add(egui::ProgressBar::new(t.fraction()).desired_height(10.0).fill(ACCENT).corner_radius(5));
                let mut info = format!("{} de {}", crate::xfer::human(t.done), crate::xfer::human(t.total));
                let v = t.speed();
                if v > 0.0 {
                    info += &format!("  ·  {}/s", crate::xfer::human(v as u64));
                }
                if let Some(eta) = t.eta().filter(|_| t.done < t.total) {
                    info += &format!("  ·  falta {}", duration(eta));
                }
                ui.label(RichText::new(info).small().color(MUTED));
            });
            ui.add_space(4.0);
        } else if let Some(n) = note {
            ui.label(RichText::new(format!("📋  {n}")).small().color(MUTED));
        }
    }

    fn sidebar_update(&mut self, ui: &mut egui::Ui) {
        let st = self.update.lock().unwrap().clone();
        let Some(avail) = st.available.clone() else { return };
        Frame::new()
            .fill(ACCENT.gamma_multiply(0.12))
            .stroke(Stroke::new(1.0, ACCENT.gamma_multiply(0.5)))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.label(RichText::new(format!("Nova versão v{}", avail.version)).small().strong());
                match &st.phase {
                    crate::update::Phase::Downloading { done, total } => {
                        let f = if *total == 0 { 0.0 } else { *done as f32 / *total as f32 };
                        ui.add(egui::ProgressBar::new(f).desired_height(6.0).fill(ACCENT).corner_radius(3));
                        ui.label(RichText::new("Baixando…").small().color(MUTED));
                    }
                    phase => {
                        if let crate::update::Phase::Failed(e) = phase {
                            ui.label(RichText::new(e).small().color(RED));
                        }
                        let busy = self.shared.read(|s| s.transfer.is_some());
                        let b = ui.add_enabled(!busy, egui::Button::new(RichText::new("⬇  Atualizar").strong()));
                        let b = if busy { b.on_disabled_hover_text("Espere a transferência de arquivos terminar") } else { b };
                        if b.clicked() {
                            self.run_update(ui.ctx().clone(), avail.clone());
                        }
                    }
                }
            });
        ui.add_space(8.0);
    }

    fn run_update(&mut self, ctx: egui::Context, avail: crate::update::Available) {
        let st = self.update.clone();
        st.lock().unwrap().phase = crate::update::Phase::Downloading { done: 0, total: 0 };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = crate::update::install(&avail, |done, total| {
                st.lock().unwrap().phase = crate::update::Phase::Downloading { done, total };
                ctx.request_repaint();
            });
            match r {
                Ok(exe) => {
                    let _ = tx.send(exe);
                    ctx.request_repaint();
                }
                Err(e) => {
                    log::warn!("atualização falhou: {e:#}");
                    st.lock().unwrap().phase = crate::update::Phase::Failed(format!("{e:#}"));
                    ctx.request_repaint();
                }
            }
        });
        self.update_done = Some(rx);
    }

    /// Instalada: para tudo (solta captura, desmonta pasta virtual) e reabre.
    fn finish_update(&mut self) {
        let Some(rx) = &self.update_done else { return };
        let Ok(exe) = rx.try_recv() else { return };
        self.update_done = None;
        let was_running = self.running();
        self.stop();
        if was_running {
            // A versão nova inicia sozinha se este estava rodando.
            self.cfg.auto_start = true;
        }
        self.save_now();
        match crate::update::relaunch(&exe) {
            Ok(()) => std::process::exit(0),
            Err(e) => self.update.lock().unwrap().phase = crate::update::Phase::Failed(format!("reabrir falhou: {e:#}")),
        }
    }

    /// Barra compacta na barra lateral: aparece em qualquer aba.
    fn sidebar_transfer(&self, ui: &mut egui::Ui) {
        let Some(t) = self.shared.read(|s| s.transfer.clone()) else { return };
        Frame::new()
            .fill(CARD)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                let verb = if t.sending { "⬆ Enviando" } else { "⬇ Recebendo" };
                ui.horizontal(|ui| {
                    ui.label(RichText::new(verb).small().strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(format!("{:.0}%", t.fraction() * 100.0)).small().strong().color(ACCENT));
                    });
                });
                ui.add(egui::ProgressBar::new(t.fraction()).desired_height(6.0).fill(ACCENT).corner_radius(3));
                let label: String = if t.label.chars().count() > 22 {
                    t.label.chars().take(21).collect::<String>() + "…"
                } else {
                    t.label.clone()
                };
                ui.label(RichText::new(label).small().color(MUTED));
            });
        ui.add_space(8.0);
    }

    fn layout_page(&mut self, ui: &mut egui::Ui) {
        page_header(ui, "Telas", "Arraste a tela do outro PC para onde ela fica na sua mesa.");
        if self.cfg.role == Role::Client {
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("ℹ  A posição das telas é configurada no servidor").strong());
                ui.label(RichText::new("Abra o lan-keyboard no PC com o teclado e o mouse e ajuste por lá.").color(MUTED));
            });
            return;
        }
        let local_name = crate::server::hostname();
        let remote_name = self.peer.clone().unwrap_or_else(|| "Outro PC".into());
        card().inner_margin(Margin::same(10)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_height((ui.available_height() - 40.0).max(200.0));
            layout::show(ui, &mut self.cfg, &self.local_monitors, &local_name, &remote_name);
        });
        ui.label(RichText::new(format!(
            "A tela remota está {} desta. Leve o cursor por essa borda para trocar de PC.",
            side_name(self.cfg.remote_side)
        )).small().color(MUTED));
    }

    fn settings_page(&mut self, ui: &mut egui::Ui) {
        page_header(ui, "Ajustes", "Mouse, recursos extras e atalhos.");
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                section(ui, "Mouse no cliente");
                setting_row(ui, "Sensibilidade", "Velocidade do cursor neste PC quando controlado.", |ui| {
                    ui.add(egui::Slider::new(&mut self.cfg.sensitivity, 0.25..=3.0).suffix("×").fixed_decimals(2));
                });
                ui.add_space(4.0);
                setting_row(ui, "Rolagem", "Velocidade da roda do mouse.", |ui| {
                    ui.add(egui::Slider::new(&mut self.cfg.scroll_speed, 0.25..=3.0).suffix("×").fixed_decimals(2));
                });
            });
            ui.add_space(4.0);
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                section(ui, "Recursos");
                setting_row(ui, "Clipboard compartilhado", "Ctrl+C num PC, Ctrl+V no outro.", |ui| {
                    toggle(ui, &mut self.cfg.share_clipboard);
                });
                ui.add_space(4.0);
                ui.add_enabled_ui(self.cfg.share_clipboard, |ui| {
                    setting_row(
                        ui,
                        "Arquivos, pastas e imagens",
                        "Copiados no gerenciador de arquivos ou prints. Só são transferidos quando o cursor chega no outro PC.",
                        |ui| {
                            toggle(ui, &mut self.cfg.share_files);
                        },
                    );
                    ui.add_space(4.0);
                    ui.add_enabled_ui(self.cfg.share_files, |ui| {
                        setting_row(ui, "Limite por cópia", "Cópias maiores que isso vindas do outro PC são ignoradas.", |ui| {
                            ui.add(egui::DragValue::new(&mut self.cfg.max_transfer_gb).range(0.1..=1000.0).speed(0.1).suffix(" GB"));
                        });
                    });
                });
                ui.add_space(4.0);
                setting_row(ui, "Manter o outro PC acordado", "Evita bloqueio e descanso de tela enquanto você usa este.", |ui| {
                    toggle(ui, &mut self.cfg.keep_awake);
                });
            });
            ui.add_space(4.0);
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                section(ui, "Avançado");
                setting_row(ui, "Área total dos monitores", "Soma de todos os monitores deste PC. Detectada sozinha; ajuste só se a troca de tela errar a posição.", |ui| {
                    ui.add(egui::DragValue::new(&mut self.cfg.local_size.1).range(240..=16384).speed(0.0));
                    ui.label(RichText::new("×").color(MUTED));
                    ui.add(egui::DragValue::new(&mut self.cfg.local_size.0).range(320..=16384).speed(0.0));
                });
                ui.add_space(4.0);
                setting_row(ui, "Atalho de emergência", "Devolve o teclado e o mouse para este PC.", |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    keycap(ui, "Pause");
                    ui.label(RichText::new("+").color(MUTED));
                    keycap(ui, "Alt");
                    ui.label(RichText::new("+").color(MUTED));
                    keycap(ui, "Ctrl");
                });
            });
            ui.add_space(6.0);
            ui.label(RichText::new(format!("Config salva automaticamente em {}", Config::path().display())).small().color(MUTED));
        });
    }
}

impl App {
    /// Dev: `LANKB_SHOT=arq.png LANKB_TAB=0|1|2` salva print da janela e sai.
    #[cfg(debug_assertions)]
    fn dev_screenshot(&mut self, ctx: &egui::Context) {
        let Some(path) = std::env::var_os("LANKB_SHOT") else { return };
        self.frames += 1;
        if self.frames == 1 && std::env::var_os("LANKB_FAKE_TRANSFER").is_some() {
            self.worker = None;
            self.shared.update(|s| {
                s.transfer = Some(crate::worker::TransferInfo {
                    sending: false,
                    label: "Fotos das férias 2026".into(),
                    done: 1_288_490_188,
                    total: 3_221_225_472,
                    started: Instant::now() - Duration::from_secs(12),
                })
            });
        }
        if self.frames == 1 {
            self.tab = match std::env::var("LANKB_TAB").as_deref() {
                Ok("1") => Tab::Layout,
                Ok("2") => Tab::Settings,
                _ => Tab::Connection,
            };
        }
        ctx.request_repaint();
        if self.frames == 30 {
            ctx.request_screenshot(move |img| {
                let [w, h] = img.size;
                let rgba: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
                let _ = image::save_buffer(&path, &rgba, w as u32, h as u32, image::ColorType::Rgba8);
                std::process::exit(0);
            });
        }
    }
}

#[derive(Clone)]
struct UpdateState {
    available: Option<crate::update::Available>,
    phase: crate::update::Phase,
}

/// Consulta o GitHub uma vez ao abrir (em segundo plano; falha = silêncio).
fn start_update_check(ctx: egui::Context) -> std::sync::Arc<std::sync::Mutex<UpdateState>> {
    let st = std::sync::Arc::new(std::sync::Mutex::new(UpdateState { available: None, phase: crate::update::Phase::Idle }));
    let s2 = st.clone();
    std::thread::spawn(move || match crate::update::check() {
        Ok(Some(a)) => {
            log::info!("nova versão disponível: {}", a.version);
            s2.lock().unwrap().available = Some(a);
            ctx.request_repaint();
        }
        Ok(None) => {}
        Err(e) => log::info!("não deu para verificar atualizações: {e:#}"),
    });
    st
}

fn duration(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}min {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}min", secs / 3600, secs % 3600 / 60),
    }
}

/// Campos que exigem reiniciar o worker p/ valer.
fn same_runtime(a: &Config, b: &Config) -> bool {
    let strip = |c: &Config| Config { local_size: (0, 0), remote_size: (0, 0), remote_monitors: Vec::new(), ..c.clone() };
    strip(a) == strip(b)
}

fn side_name(s: crate::config::Side) -> &'static str {
    use crate::config::Side::*;
    match s {
        Left => "à esquerda",
        Right => "à direita",
        Top => "acima",
        Bottom => "abaixo",
    }
}

fn nav_item(ui: &mut egui::Ui, selected: bool, icon: &str, label: &str) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::click());
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 8.0, ACCENT.gamma_multiply(0.16));
        p.rect_filled(egui::Rect::from_min_size(rect.left_top() + vec2(0.0, 9.0), vec2(3.0, 22.0)), 2.0, ACCENT);
    } else if resp.hovered() {
        p.rect_filled(rect, 8.0, CARD_HI);
    }
    let c = if selected { TEXT } else { MUTED };
    p.text(rect.left_center() + vec2(16.0, 0.0), egui::Align2::LEFT_CENTER, icon, egui::FontId::proportional(16.0), if selected { ACCENT } else { MUTED });
    p.text(rect.left_center() + vec2(44.0, 0.0), egui::Align2::LEFT_CENTER, label, egui::FontId::proportional(14.5), c);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// IP da interface com rota padrão (não envia nada pela rede).
fn local_ip() -> Option<String> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    Some(s.local_addr().ok()?.ip().to_string())
}

impl Drop for App {
    /// Fechar a janela para o servidor/cliente e solta a captura antes de sair.
    fn drop(&mut self) {
        self.stop();
    }
}

impl eframe::App for App {
    fn on_exit(&mut self) {
        self.stop();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.cfg.auto_start && self.worker.is_none() {
            self.cfg.auto_start = false;
            self.start();
        }
        let (status, local, remote, peer, remote_mons) = self
            .shared
            .read(|s| (s.status.clone(), s.local_size, s.remote_size, s.peer.clone(), s.remote_monitors.clone()));
        if let Some(m) = remote_mons {
            self.cfg.remote_monitors = m;
        }
        if !status.is_empty() {
            self.status = status;
        }
        self.peer = peer;
        if let Some(l) = local {
            self.cfg.local_size = l;
        }
        if let Some(r) = remote {
            self.cfg.remote_size = r;
        }

        egui::Panel::left("nav")
            .exact_size(200.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::new().fill(SIDEBAR).inner_margin(Margin::symmetric(12, 0)).stroke(Stroke::new(1.0, BORDER)))
            .show(ui, |ui| self.sidebar(ui));
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG).inner_margin(Margin { left: 28, right: 28, top: 24, bottom: 20 }))
            .show(ui, |ui| {
                self.restart_banner(ui);
                match self.tab {
                    Tab::Connection => {
                        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.connection_page(ui));
                    }
                    Tab::Layout => self.layout_page(ui),
                    Tab::Settings => self.settings_page(ui),
                }
            });
        self.finish_update();
        self.autosave(ui.ctx());
        self.update_title(ui.ctx());
        #[cfg(debug_assertions)]
        self.dev_screenshot(ui.ctx());
    }
}
