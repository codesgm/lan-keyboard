//! Atualização pelo GitHub Releases, com assinatura ed25519.
//!
//! Ao abrir: consulta a última release. Se for mais nova, a GUI mostra o botão
//! "Atualizar". Ao clicar: baixa o binário deste SO e a assinatura `.sig`,
//! confere com a chave pública embutida e só então troca o executável e reabre.
//! Sem assinatura válida, nada é instalado.

use anyhow::Context as _;
use ed25519_dalek::{Signature, VerifyingKey};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

const LATEST: &str = "https://api.github.com/repos/codesgm/lan-keyboard/releases/latest";
/// Par da chave privada guardada no secret `RELEASE_SIGNING_KEY` do GitHub Actions.
const PUBLIC_KEY: [u8; 32] = hex32("16709331b104d6f5d49a3ef2e81cacb6411ea7e020afde73ae8dcd5d9cf42752");
const MAX_BINARY: u64 = 256 << 20;

#[cfg(target_os = "linux")]
const ASSET: &str = "lan-keyboard-linux-x64";
#[cfg(windows)]
const ASSET: &str = "lan-keyboard-windows-x64.exe";

const fn hex32(s: &str) -> [u8; 32] {
    let b = s.as_bytes();
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        out[i] = (nib(b[2 * i]) << 4) | nib(b[2 * i + 1]);
        i += 1;
    }
    out
}

const fn nib(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        _ => panic!("hex inválido"),
    }
}

#[derive(Clone, Debug)]
pub struct Available {
    pub version: String,
    bin_url: String,
    sig_url: String,
    size: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Idle,
    Downloading { done: u64, total: u64 },
    Failed(String),
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(600)))
        .user_agent(concat!("lan-keyboard/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let mut it = s.trim().trim_start_matches('v').split('.').map(|p| p.parse::<u64>().ok());
    Some((it.next()??, it.next()??, it.next()??))
}

/// Build de desenvolvimento (rodando de `target/`) não se atualiza.
fn is_dev_build() -> bool {
    std::env::current_exe().map(|p| p.components().any(|c| c.as_os_str() == "target")).unwrap_or(true)
}

/// Versão nova disponível? `Ok(None)` = já está na última (ou build de dev).
pub fn check() -> anyhow::Result<Option<Available>> {
    if is_dev_build() {
        return Ok(None);
    }
    let rel: serde_json::Value = agent()
        .get(LATEST)
        .header("Accept", "application/vnd.github+json")
        .call()?
        .body_mut()
        .with_config()
        .limit(4 << 20)
        .read_json()?;
    let tag = rel["tag_name"].as_str().context("release sem tag")?;
    let (Some(new), Some(cur)) = (parse_version(tag), parse_version(env!("CARGO_PKG_VERSION"))) else {
        return Ok(None);
    };
    if new <= cur {
        return Ok(None);
    }
    let assets = rel["assets"].as_array().context("release sem arquivos")?;
    let find = |name: &str| assets.iter().find(|a| a["name"].as_str() == Some(name));
    let (Some(bin), Some(sig)) = (find(ASSET), find(&format!("{ASSET}.sig"))) else {
        log::info!("atualização {tag}: sem binário assinado para este SO ainda");
        return Ok(None);
    };
    let url = |a: &serde_json::Value| a["browser_download_url"].as_str().map(str::to_owned);
    Ok(Some(Available {
        version: tag.trim_start_matches('v').to_owned(),
        bin_url: url(bin).context("sem link")?,
        sig_url: url(sig).context("sem link")?,
        size: bin["size"].as_u64().unwrap_or(0),
    }))
}

/// Baixa, confere a assinatura e troca o executável. Não reinicia.
pub fn install(a: &Available, progress: impl Fn(u64, u64)) -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe()?.canonicalize()?;
    install_to(a, &exe, progress)?;
    Ok(exe)
}

fn install_to(a: &Available, exe: &Path, progress: impl Fn(u64, u64)) -> anyhow::Result<()> {
    let dir = exe.parent().context("executável sem pasta")?;
    anyhow::ensure!(a.size <= MAX_BINARY, "arquivo grande demais");

    let sig = agent().get(&a.sig_url).call()?.body_mut().with_config().limit(1024).read_to_vec()?;
    let sig = Signature::from_slice(&sig).context("assinatura inválida")?;

    // Baixa na mesma pasta do executável (troca atômica no mesmo disco).
    let tmp = dir.join(format!(".{ASSET}.new"));
    let mut resp = agent().get(&a.bin_url).call()?;
    let total = resp.body().content_length().unwrap_or(a.size);
    anyhow::ensure!(total <= MAX_BINARY, "arquivo grande demais");
    let mut reader = resp.body_mut().with_config().limit(MAX_BINARY).reader();
    let mut data = Vec::with_capacity(total as usize);
    let mut buf = vec![0u8; 256 << 10];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
        progress(data.len() as u64, total);
    }
    VerifyingKey::from_bytes(&PUBLIC_KEY)?
        .verify_strict(&data, &sig)
        .map_err(|_| anyhow::anyhow!("assinatura não confere: atualização recusada"))?;

    {
        let mut f = std::fs::File::create(&tmp).with_context(|| format!("sem permissão para gravar em {}", dir.display()))?;
        f.write_all(&data)?;
        f.sync_all()?;
    }
    replace(&tmp, exe)?;
    log::info!("atualizado para {}", a.version);
    Ok(())
}

#[cfg(unix)]
fn replace(new: &Path, exe: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(new, std::fs::Permissions::from_mode(0o755))?;
    // Renomear por cima funciona com o programa aberto (o antigo continua em memória).
    std::fs::rename(new, exe)?;
    Ok(())
}

#[cfg(windows)]
fn replace(new: &Path, exe: &Path) -> anyhow::Result<()> {
    // Executável aberto não pode ser sobrescrito, mas pode ser renomeado.
    let old = exe.with_extension("exe.old");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(exe, &old)?;
    if let Err(e) = std::fs::rename(new, exe) {
        let _ = std::fs::rename(&old, exe);
        return Err(e.into());
    }
    Ok(())
}

/// Windows: apaga o `.old` da atualização anterior.
pub fn cleanup_old() {
    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(exe.with_extension("exe.old"));
    }
}

/// Abre a versão nova com os mesmos argumentos.
pub fn relaunch(exe: &Path) -> anyhow::Result<()> {
    std::process::Command::new(exe).args(std::env::args_os().skip(1)).spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("v0.10.2"), Some((0, 10, 2)));
        assert!(parse_version("v0.10.0") > parse_version("0.9.9"));
        assert_eq!(parse_version("v1.2"), None);
    }

    /// A chave embutida confere assinaturas feitas pelo `openssl` do CI.
    #[test]
    fn verifies_openssl_signature() {
        let key = dirs::config_dir().unwrap().join("lan-keyboard-release/signing.pem");
        if !key.exists() {
            return; // só na máquina que tem a chave
        }
        let dir = std::env::temp_dir().join(format!("lankb-sig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (f, s) = (dir.join("bin"), dir.join("bin.sig"));
        std::fs::write(&f, b"conteudo do binario").unwrap();
        let st = std::process::Command::new("openssl")
            .args(["pkeyutl", "-sign", "-rawin", "-inkey"])
            .arg(&key)
            .arg("-in")
            .arg(&f)
            .arg("-out")
            .arg(&s)
            .status()
            .unwrap();
        assert!(st.success());
        let sig = Signature::from_slice(&std::fs::read(&s).unwrap()).unwrap();
        let vk = VerifyingKey::from_bytes(&PUBLIC_KEY).unwrap();
        assert!(vk.verify_strict(b"conteudo do binario", &sig).is_ok());
        assert!(vk.verify_strict(b"conteudo adulterado", &sig).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Fluxo completo contra um servidor HTTP local: troca o "executável" com
    /// assinatura válida; com assinatura de outro conteúdo, recusa e não mexe.
    #[test]
    fn install_replaces_only_when_signed() {
        let key = dirs::config_dir().unwrap().join("lan-keyboard-release/signing.pem");
        if !key.exists() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("lankb-upd-{}", std::process::id()));
        let www = dir.join("www");
        std::fs::create_dir_all(&www).unwrap();
        std::fs::write(www.join("bin"), b"versao nova").unwrap();
        std::fs::write(www.join("outro"), b"outra coisa").unwrap();
        for f in ["bin", "outro"] {
            let st = std::process::Command::new("openssl")
                .args(["pkeyutl", "-sign", "-rawin", "-inkey"])
                .arg(&key)
                .arg("-in")
                .arg(www.join(f))
                .arg("-out")
                .arg(www.join(format!("{f}.sig")))
                .status()
                .unwrap();
            assert!(st.success());
        }
        let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = srv.local_addr().unwrap().port();
        let root = www.clone();
        std::thread::spawn(move || {
            for s in srv.incoming() {
                let mut s = s.unwrap();
                let mut req = [0u8; 2048];
                let n = s.read(&mut req).unwrap();
                let line = String::from_utf8_lossy(&req[..n]);
                let path = line.split_whitespace().nth(1).unwrap_or("/").trim_start_matches('/').to_string();
                let body = std::fs::read(root.join(&path)).unwrap_or_default();
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = s.write_all(&body);
            }
        });
        let exe = dir.join("app");
        std::fs::write(&exe, b"versao velha").unwrap();
        let url = |p: &str| format!("http://127.0.0.1:{port}/{p}");

        // Assinatura de outro arquivo: recusa.
        let bad = Available { version: "9.9.9".into(), bin_url: url("bin"), sig_url: url("outro.sig"), size: 0 };
        assert!(install_to(&bad, &exe, |_, _| {}).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"versao velha");

        // Certa: troca e fica executável.
        let good = Available { version: "9.9.9".into(), bin_url: url("bin"), sig_url: url("bin.sig"), size: 0 };
        install_to(&good, &exe, |_, _| {}).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"versao nova");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&exe).unwrap().permissions().mode() & 0o777, 0o755);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
