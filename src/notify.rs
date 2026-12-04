//! Notificações do sistema (best effort: falha só vira log).
//! Linux: org.freedesktop.Notifications (GNOME); um aviso novo substitui o
//! anterior, não empilha. Windows: toast.

pub fn show(summary: &str, body: &str) {
    let (s, b) = (summary.to_owned(), body.to_owned());
    std::thread::spawn(move || {
        if let Err(e) = imp(&s, &b) {
            log::debug!("notificação falhou: {e:#}");
        }
    });
}

#[cfg(all(test, target_os = "linux"))]
#[test]
#[ignore]
fn shows_on_gnome() {
    imp("lan-keyboard: teste", "Notificação de teste da transferência.").unwrap();
}

#[cfg(target_os = "linux")]
fn imp(summary: &str, body: &str) -> anyhow::Result<()> {
    use ashpd::zbus::Variant as Value;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU32, Ordering};
    static LAST_ID: AtomicU32 = AtomicU32::new(0);

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(async {
        let conn = ashpd::zbus::Connection::session().await?;
        let mut hints: HashMap<&str, Value> = HashMap::new();
        hints.insert("desktop-entry", Value::from(crate::desktop_entry::APP_ID));
        let reply = conn
            .call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "Notify",
                &(
                    "lan-keyboard",
                    LAST_ID.load(Ordering::Relaxed),
                    crate::desktop_entry::APP_ID,
                    summary,
                    body,
                    Vec::<&str>::new(),
                    hints,
                    6000i32,
                ),
            )
            .await?;
        let id: u32 = reply.body().deserialize()?;
        LAST_ID.store(id, Ordering::Relaxed);
        anyhow::Ok(())
    })
}

#[cfg(windows)]
fn imp(summary: &str, body: &str) -> anyhow::Result<()> {
    notify_rust::Notification::new().summary(summary).body(body).show()?;
    Ok(())
}
