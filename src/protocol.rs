use crate::config::Side;
use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Msg {
    /// `monitors`: posição/tamanho de cada monitor (p/ desenhar na aba Telas).
    Hello { version: u32, host: String, screen: (u32, u32), monitors: Vec<crate::monitors::Monitor> },
    /// Movimento relativo em pixels lógicos do servidor.
    MouseMove { dx: f32, dy: f32 },
    MouseButton { button: Button, down: bool },
    /// Unidades de 1/120 de "clique" de roda (mesmo padrão do Windows). dy > 0 = rolar p/ baixo.
    Scroll { dx: i32, dy: i32 },
    /// `hid` = USB HID usage code (página 0x07).
    Key { hid: u16, down: bool },
    /// Cursor entrou na tela do cliente pela borda `edge` (borda do cliente), em `pos` (0..1).
    Enter { edge: Side, pos: f32 },
    /// Cursor saiu da tela do cliente pela borda `edge`, em `pos` (0..1).
    Leave { edge: Side, pos: f32 },
    /// Solta tudo e para de injetar (atalho de emergência / perda de foco).
    ReleaseAll,
    Heartbeat,
    /// Usuário ativo deste lado: o outro PC não deve entrar em descanso/bloqueio.
    Awake,
    /// Texto copiado neste PC.
    Clipboard { text: String },

    // --- Arquivos/imagens do clipboard (ver xfer.rs) ---
    /// Arquivos ou imagem copiados neste PC. Só metadados; o conteúdo vai por
    /// uma conexão de dados separada, quando o cursor chega no outro PC.
    ClipOffer(Offer),
    /// Servidor pede ao cliente que envie a oferta `id` (servidor não abre conexões).
    ClipPull { id: u64 },
    /// 1ª mensagem de uma conexão de dados (no lugar do Hello).
    /// `push`: cliente envia a oferta dele; senão, baixa a do servidor.
    DataHello { version: u32, id: u64, push: bool },
    /// Item da transferência. `path` relativo, separado por `/`.
    FileEntry { path: String, dir: bool, size: u64, exec: bool },
    FileChunk(Chunk),
    FileDone,
    FileAbort(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OfferKind {
    Files,
    Image,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub id: u64,
    pub kind: OfferKind,
    /// Soma dos tamanhos dos arquivos (bytes).
    pub total: u64,
    /// Número de itens (arquivos + pastas).
    pub count: u32,
    /// Nomes de primeiro nível (só p/ exibir).
    pub names: Vec<String>,
}

/// Pedaço de arquivo. Debug não imprime os bytes.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chunk(pub Vec<u8>);

impl std::fmt::Debug for Chunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Chunk({} bytes)", self.0.len())
    }
}
