//! Windows: arquivos do outro PC como "arquivos virtuais" no clipboard
//! (FileGroupDescriptorW + FileContents). Ao colar, o Explorer lê cada arquivo
//! por um IStream nosso; cada leitura busca o trecho no outro PC. Os bytes vão
//! direto para a pasta onde você colou, com a janela de progresso do Explorer.
//!
//! O objeto vive numa thread STA própria (exigência do OLE). Nunca chamamos
//! OleFlushClipboard: isso obrigaria a baixar tudo ao sair.

use crate::remote::{Entry, Reader};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc as std_mpsc;
use windows::Win32::Foundation::{
    DV_E_FORMATETC, DV_E_LINDEX, E_NOTIMPL, FILETIME, HGLOBAL, LPARAM, OLE_E_ADVISENOTSUPPORTED, S_FALSE, S_OK,
    STG_E_INVALIDFUNCTION, STG_E_READFAULT, WPARAM,
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{
    DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC,
    IEnumSTATDATA, ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATSTG, STGC, STGMEDIUM,
    STGMEDIUM_0, STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET, TYMED_HGLOBAL,
    TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{DROPEFFECT_COPY, OleInitialize, OleIsCurrentClipboard, OleSetClipboard};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{
    CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_PREFERREDDROPEFFECT, FD_ATTRIBUTES, FD_FILESIZE, FD_PROGRESSUI,
    FD_UNICODE, FD_WRITESTIME, FILEDESCRIPTORW, SHCreateStdEnumFmtEtc,
};
use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, MSG, PostThreadMessageW, TranslateMessage, WM_APP, WM_QUIT};
use windows::core::{BOOL, HRESULT, Ref, implement};

const WM_SET: u32 = WM_APP + 1;
// Layout do SDK (pshpack1): o Explorer lê o descritor byte a byte.
const _: () = assert!(size_of::<FILEDESCRIPTORW>() == 592);

/// Arquivos para pôr no clipboard.
pub struct Files {
    pub reader: Arc<Reader>,
    pub rt: tokio::runtime::Handle,
}

/// Thread STA dona do clipboard virtual.
pub struct VClip {
    tx: std_mpsc::Sender<Files>,
    thread_id: u32,
}

impl VClip {
    pub fn start() -> anyhow::Result<Self> {
        let (tx, rx) = std_mpsc::channel::<Files>();
        let (id_tx, id_rx) = std_mpsc::channel();
        std::thread::spawn(move || sta(rx, id_tx));
        let thread_id = id_rx.recv()??;
        Ok(Self { tx, thread_id })
    }

    pub fn set(&self, f: Files) {
        if self.tx.send(f).is_ok() {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_SET, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl Drop for VClip {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

fn sta(rx: std_mpsc::Receiver<Files>, id_tx: std_mpsc::Sender<anyhow::Result<u32>>) {
    if let Err(e) = unsafe { OleInitialize(None) } {
        let _ = id_tx.send(Err(anyhow::anyhow!("OleInitialize: {e}")));
        return;
    }
    let fmts = Formats::register();
    // Fila de mensagens existe a partir do 1º GetMessage/PeekMessage; o id já vale.
    let _ = id_tx.send(Ok(unsafe { GetCurrentThreadId() }));
    let mut current: Option<IDataObject> = None;
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        if msg.hwnd.is_invalid() && msg.message == WM_SET {
            while let Ok(f) = rx.try_recv() {
                let obj: IDataObject = DataObject::new(f, fmts).into();
                match unsafe { OleSetClipboard(&obj) } {
                    Ok(()) => current = Some(obj),
                    Err(e) => log::warn!("clipboard: OleSetClipboard falhou: {e}"),
                }
            }
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    // Ao sair: se ainda somos donos, esvazia (sem OleFlushClipboard).
    if let Some(obj) = current {
        if unsafe { OleIsCurrentClipboard(&obj) }.is_ok() {
            let _ = unsafe { OleSetClipboard(None) };
        }
    }
}

#[derive(Clone, Copy)]
struct Formats {
    descriptor: u16,
    contents: u16,
    effect: u16,
}

impl Formats {
    fn register() -> Self {
        unsafe {
            Self {
                descriptor: RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) as u16,
                contents: RegisterClipboardFormatW(CFSTR_FILECONTENTS) as u16,
                effect: RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) as u16,
            }
        }
    }
}

fn filetime(unix: i64) -> FILETIME {
    let t = (unix.max(0) as u64 + 11_644_473_600) * 10_000_000;
    FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 }
}

/// Caminho relativo com `\`, em UTF-16, cabendo em 260 (com o nulo).
fn win_name(e: &Entry) -> Option<[u16; 260]> {
    let s: Vec<String> = e.rel.iter().map(|c| c.to_string_lossy().into_owned()).collect();
    let w: Vec<u16> = s.join("\\").encode_utf16().collect();
    if w.is_empty() || w.len() >= 260 {
        return None;
    }
    let mut out = [0u16; 260];
    out[..w.len()].copy_from_slice(&w);
    Some(out)
}

fn hglobal(bytes: &[u8]) -> windows::core::Result<HGLOBAL> {
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let p = GlobalLock(h) as *mut u8;
        if p.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = GlobalUnlock(h);
        Ok(h)
    }
}

#[implement(IDataObject)]
struct DataObject {
    files: Files,
    fmts: Formats,
    /// Índices (na lista) dos itens que cabem no descritor.
    items: Vec<u32>,
}

impl DataObject {
    fn new(files: Files, fmts: Formats) -> Self {
        let items = files
            .reader
            .remote
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                let ok = win_name(e).is_some();
                if !ok {
                    log::warn!("clipboard: caminho longo demais para o Explorer, ignorado: {}", e.rel.display());
                }
                ok
            })
            .map(|(i, _)| i as u32)
            .collect();
        Self { files, fmts, items }
    }

    fn descriptor(&self) -> Vec<u8> {
        let n = self.items.len();
        let mut buf = vec![0u8; 4 + n * size_of::<FILEDESCRIPTORW>()];
        buf[..4].copy_from_slice(&(n as u32).to_le_bytes());
        for (k, &i) in self.items.iter().enumerate() {
            let e = &self.files.reader.remote.entries[i as usize];
            let d = FILEDESCRIPTORW {
                dwFlags: (FD_ATTRIBUTES.0 | FD_FILESIZE.0 | FD_WRITESTIME.0 | FD_PROGRESSUI.0 | FD_UNICODE.0) as u32,
                dwFileAttributes: if e.dir { FILE_ATTRIBUTE_DIRECTORY.0 } else { FILE_ATTRIBUTE_NORMAL.0 },
                ftLastWriteTime: filetime(e.mtime),
                nFileSizeHigh: (e.size >> 32) as u32,
                nFileSizeLow: e.size as u32,
                cFileName: win_name(e).unwrap(),
                ..Default::default()
            };
            let off = 4 + k * size_of::<FILEDESCRIPTORW>();
            let bytes = unsafe {
                std::slice::from_raw_parts(&d as *const FILEDESCRIPTORW as *const u8, size_of::<FILEDESCRIPTORW>())
            };
            buf[off..off + bytes.len()].copy_from_slice(bytes);
        }
        buf
    }

    fn supported(&self, f: &FORMATETC) -> HRESULT {
        if f.dwAspect != DVASPECT_CONTENT.0 {
            return DV_E_FORMATETC;
        }
        let (fmt, tymed) = (f.cfFormat, f.tymed as i32);
        if fmt == self.fmts.descriptor || fmt == self.fmts.effect {
            if tymed & TYMED_HGLOBAL.0 != 0 { S_OK } else { DV_E_FORMATETC }
        } else if fmt == self.fmts.contents {
            if tymed & TYMED_ISTREAM.0 == 0 {
                return DV_E_FORMATETC;
            }
            // lindex -1 aparece em consultas genéricas.
            if f.lindex == -1 || (f.lindex >= 0 && (f.lindex as usize) < self.items.len()) { S_OK } else { DV_E_LINDEX }
        } else {
            DV_E_FORMATETC
        }
    }
}

impl IDataObject_Impl for DataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        let f = unsafe { pformatetcin.as_ref() }.ok_or_else(|| windows::core::Error::from(DV_E_FORMATETC))?;
        self.supported(f).ok()?;
        if f.cfFormat == self.fmts.descriptor {
            let h = hglobal(&self.descriptor())?;
            return Ok(STGMEDIUM { tymed: TYMED_HGLOBAL.0 as u32, u: STGMEDIUM_0 { hGlobal: h }, pUnkForRelease: Default::default() });
        }
        if f.cfFormat == self.fmts.effect {
            let h = hglobal(&DROPEFFECT_COPY.0.to_le_bytes())?;
            return Ok(STGMEDIUM { tymed: TYMED_HGLOBAL.0 as u32, u: STGMEDIUM_0 { hGlobal: h }, pUnkForRelease: Default::default() });
        }
        // FileContents
        let k = usize::try_from(f.lindex).map_err(|_| windows::core::Error::from(DV_E_LINDEX))?;
        let &entry = self.items.get(k).ok_or_else(|| windows::core::Error::from(DV_E_LINDEX))?;
        let e = &self.files.reader.remote.entries[entry as usize];
        if e.dir {
            return Err(DV_E_LINDEX.into());
        }
        let stream: IStream = Stream {
            reader: self.files.reader.clone(),
            rt: self.files.rt.clone(),
            entry,
            size: e.size,
            mtime: e.mtime,
            pos: Mutex::new(0),
        }
        .into();
        Ok(STGMEDIUM {
            tymed: TYMED_ISTREAM.0 as u32,
            u: STGMEDIUM_0 { pstm: std::mem::ManuallyDrop::new(Some(stream)) },
            pUnkForRelease: Default::default(),
        })
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        match unsafe { pformatetc.as_ref() } {
            Some(f) => self.supported(f),
            None => DV_E_FORMATETC,
        }
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, pout: *mut FORMATETC) -> HRESULT {
        if let Some(o) = unsafe { pout.as_mut() } {
            o.ptd = std::ptr::null_mut();
        }
        E_NOTIMPL
    }

    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> windows::core::Result<()> {
        // Explorer avisa "Performed DropEffect"/"Paste Succeeded"; não precisamos.
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, dir: u32) -> windows::core::Result<IEnumFORMATETC> {
        if dir != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let f = |cf: u16, tymed: i32, lindex: i32| FORMATETC {
            cfFormat: cf,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex,
            tymed: tymed as u32,
        };
        let list = [
            f(self.fmts.descriptor, TYMED_HGLOBAL.0, -1),
            f(self.fmts.contents, TYMED_ISTREAM.0, -1),
            f(self.fmts.effect, TYMED_HGLOBAL.0, -1),
        ];
        unsafe { SHCreateStdEnumFmtEtc(&list) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

#[implement(IStream)]
struct Stream {
    reader: Arc<Reader>,
    rt: tokio::runtime::Handle,
    entry: u32,
    size: u64,
    mtime: i64,
    pos: Mutex<u64>,
}

impl Stream {
    /// Próximo trecho (até `max` bytes) a partir da posição atual. Vazio = fim.
    /// Bloqueia esta thread STA até os bytes chegarem (o Explorer espera).
    fn next_chunk(&self, max: u64) -> Result<Vec<u8>, String> {
        let mut pos = self.pos.lock().unwrap();
        let want = max.min(self.size.saturating_sub(*pos)).min(crate::remote::MAX_READ as u64) as u32;
        if want == 0 {
            return Ok(Vec::new());
        }
        let d = self.rt.block_on(self.reader.read(&self.rt, self.entry, self.size, *pos, want))?;
        *pos += d.len() as u64;
        Ok(d)
    }
}

impl ISequentialStream_Impl for Stream_Impl {
    fn Read(&self, pv: *mut core::ffi::c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        let mut done = 0usize;
        let mut hr = S_OK;
        while done < cb as usize {
            match self.next_chunk((cb as usize - done) as u64) {
                Ok(d) if d.is_empty() => break,
                Ok(d) => {
                    unsafe { std::ptr::copy_nonoverlapping(d.as_ptr(), (pv as *mut u8).add(done), d.len()) };
                    done += d.len();
                }
                Err(e) => {
                    log::warn!("clipboard: leitura remota falhou: {e}");
                    hr = STG_E_READFAULT;
                    break;
                }
            }
        }
        if let Some(p) = unsafe { pcbread.as_mut() } {
            *p = done as u32;
        }
        if hr != S_OK { hr } else if done < cb as usize { S_FALSE } else { S_OK }
    }

    fn Write(&self, _: *const core::ffi::c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_INVALIDFUNCTION
    }
}

impl IStream_Impl for Stream_Impl {
    fn Seek(&self, mv: i64, origin: STREAM_SEEK, newpos: *mut u64) -> windows::core::Result<()> {
        let mut pos = self.pos.lock().unwrap();
        let base = match origin {
            STREAM_SEEK_SET => 0i128,
            STREAM_SEEK_CUR => *pos as i128,
            STREAM_SEEK_END => self.size as i128,
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        let p = base + mv as i128;
        if p < 0 {
            return Err(STG_E_INVALIDFUNCTION.into());
        }
        *pos = p as u64;
        if let Some(n) = unsafe { newpos.as_mut() } {
            *n = *pos;
        }
        Ok(())
    }
    fn SetSize(&self, _: u64) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn CopyTo(&self, pstm: Ref<IStream>, cb: u64, pcbread: *mut u64, pcbwritten: *mut u64) -> windows::core::Result<()> {
        let dst = pstm.ok()?;
        let (mut read, mut written) = (0u64, 0u64);
        let r = (|| {
            while read < cb {
                let d = self.next_chunk(cb - read).map_err(|_| windows::core::Error::from(STG_E_READFAULT))?;
                if d.is_empty() {
                    break;
                }
                read += d.len() as u64;
                let mut w = 0u32;
                unsafe { dst.Write(d.as_ptr() as *const _, d.len() as u32, Some(&mut w)) }.ok()?;
                written += w as u64;
            }
            windows::core::Result::Ok(())
        })();
        if let Some(p) = unsafe { pcbread.as_mut() } {
            *p = read;
        }
        if let Some(p) = unsafe { pcbwritten.as_mut() } {
            *p = written;
        }
        r
    }
    fn Commit(&self, _: &STGC) -> windows::core::Result<()> {
        Ok(())
    }
    fn Revert(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn Stat(&self, p: *mut STATSTG, _: &STATFLAG) -> windows::core::Result<()> {
        let s = unsafe { p.as_mut() }.ok_or_else(|| windows::core::Error::from(STG_E_INVALIDFUNCTION))?;
        *s = STATSTG::default();
        // Sem nome (pwcsName nulo): o Explorer usa o nome do descritor.
        s.r#type = STGTY_STREAM.0 as u32;
        s.cbSize = self.size;
        s.mtime = filetime(self.mtime);
        Ok(())
    }
    fn Clone(&self) -> windows::core::Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}
