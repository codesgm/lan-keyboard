//! Linux: instala atalho (.desktop) + ícone no menu de apps do usuário.
//! Sem isso o GNOME mostra ícone genérico na barra/dock.

use anyhow::Context as _;

pub const APP_ID: &str = "lan-keyboard";
const ICON: &[u8] = include_bytes!("../assets/icon.png");

pub fn install() -> anyhow::Result<()> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let data = dirs::data_dir().context("sem ~/.local/share")?;
    let icon = data.join("icons/hicolor/256x256/apps").join(format!("{APP_ID}.png"));
    let desktop = data.join("applications").join(format!("{APP_ID}.desktop"));
    std::fs::create_dir_all(icon.parent().unwrap())?;
    std::fs::create_dir_all(desktop.parent().unwrap())?;
    std::fs::write(&icon, ICON)?;
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=lan-keyboard\nComment=Um teclado e mouse para dois PCs\n\
         Exec=\"{}\"\nIcon={APP_ID}\nTerminal=false\nCategories=Utility;\nStartupWMClass={APP_ID}\n",
        exe.display()
    );
    std::fs::write(&desktop, entry)?;
    let _ = std::process::Command::new("update-desktop-database").arg(desktop.parent().unwrap()).status();
    println!("Instalado: {}\nProcure \"lan-keyboard\" no menu de apps e fixe na dock (botão direito → Fixar).", desktop.display());
    Ok(())
}

pub fn uninstall() -> anyhow::Result<()> {
    let data = dirs::data_dir().context("sem ~/.local/share")?;
    let _ = std::fs::remove_file(data.join("applications").join(format!("{APP_ID}.desktop")));
    let _ = std::fs::remove_file(data.join("icons/hicolor/256x256/apps").join(format!("{APP_ID}.png")));
    println!("Atalho removido.");
    Ok(())
}
