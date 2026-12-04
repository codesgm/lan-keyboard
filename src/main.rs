#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(target_os = "linux")]
mod capture_linux;
#[cfg(windows)]
mod capture_windows;
mod awake;
mod client;
mod clipboard;
mod config;
#[cfg(target_os = "linux")]
mod desktop_entry;
mod gui;
#[cfg(target_os = "linux")]
mod inject_portal;
#[cfg(windows)]
mod inject_windows;
mod keymap;
mod monitors;
mod notify;
mod protocol;
mod remote;
mod secure;
mod server;
mod switch;
mod update;
#[cfg(windows)]
mod win_util;
#[cfg(windows)]
mod vclip_windows;
#[cfg(target_os = "linux")]
mod vfs;
mod worker;
mod xfer;

fn main() -> eframe::Result {
    let mut logger = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,zbus=warn,tracing=warn"));
    // Windows (GUI sem console): log em %APPDATA%\lan-keyboard\log.txt
    #[cfg(windows)]
    {
        let path = config::Config::path().with_file_name("log.txt");
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        if let Ok(f) = std::fs::File::create(&path) {
            logger.target(env_logger::Target::Pipe(Box::new(f)));
        }
    }
    logger.init();
    let cfg = config::Config::load();
    update::cleanup_old();
    #[cfg(target_os = "linux")]
    {
        let r = if std::env::args().any(|a| a == "--install") {
            Some(desktop_entry::install())
        } else if std::env::args().any(|a| a == "--uninstall") {
            Some(desktop_entry::uninstall())
        } else {
            None
        };
        if let Some(r) = r {
            if let Err(e) = r {
                eprintln!("erro: {e:#}");
                std::process::exit(1);
            }
            return Ok(());
        }
    }
    if std::env::args().any(|a| a == "--headless") {
        if let Err(e) = worker::run_headless(cfg) {
            log::error!("{e:#}");
            std::process::exit(1);
        }
        return Ok(());
    }
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([880.0, 620.0])
            .with_min_inner_size([760.0, 560.0])
            .with_title("lan-keyboard")
            // app_id casa com o .desktop instalado (--install) -> ícone certo na dock do GNOME.
            .with_app_id("lan-keyboard")
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
                    .expect("ícone inválido"),
            ),
        ..Default::default()
    };
    eframe::run_native(
        "lan-keyboard",
        options,
        Box::new(|cc| Ok(Box::new(gui::App::new(cfg, cc.egui_ctx.clone())))),
    )
}
