//! Sürükle-bırak. Panelden çıkan dosyalar "sanal dosya" olarak verilir: kopyalamayı,
//! ilerleme penceresini ve aynı isim sorusunu Windows Gezgini kendisi yapar.

use crate::lang::t;
use crate::files::{Hub, Item, RemoteFile, Res};
use crate::log;
use std::ffi::c_void;
use std::mem::{size_of, ManuallyDrop};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::{implement, w, Error, Result, HRESULT, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::*;
use windows::Win32::System::SystemServices::*;
use windows::Win32::UI::Shell::*;

/// Kendi sürüklememiz panele geri bırakılırsa yok sayılır.
static DRAGGING: AtomicBool = AtomicBool::new(false);

fn format(name: PCWSTR) -> u16 {
    unsafe { RegisterClipboardFormatW(name) as u16 }
}
fn descriptor() -> u16 {
    format(w!("FileGroupDescriptorW"))
}
fn contents() -> u16 {
    format(w!("FileContents"))
}
fn fmt(cf: u16, tymed: TYMED) -> FORMATETC {
    FORMATETC {
        cfFormat: cf,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: tymed.0 as u32,
    }
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct Data {
    hub: Arc<Hub>,
    paths: Vec<String>,
    /// Klasörlerin içi ancak bırakılınca listelenir, sürükleme gecikmesin.
    items: Mutex<Option<Vec<Item>>>,
    is_async: AtomicBool,
    busy: AtomicBool,
}

impl Data {
    fn items(&self) -> Result<Vec<Item>> {
        let mut i = self.items.lock().unwrap();
        if i.is_none() {
            let got = self.hub.rpc().and_then(|r| r.tree(&self.paths));
            *i = Some(got.map_err(|e| {
                log(&tf!("sürükleme: {e}", "drag: {e}"));
                Error::from(E_FAIL)
            })?);
        }
        Ok(i.clone().unwrap())
    }

    fn descriptors(&self) -> Result<HGLOBAL> {
        let items = self.items()?;
        let head = std::mem::offset_of!(FILEGROUPDESCRIPTORW, fgd);
        unsafe {
            let h = GlobalAlloc(GHND, head + items.len() * size_of::<FILEDESCRIPTORW>())?;
            let p = GlobalLock(h) as *mut u8;
            if p.is_null() {
                let _ = GlobalFree(h);
                return Err(E_OUTOFMEMORY.into());
            }
            (p as *mut u32).write_unaligned(items.len() as u32);
            for (n, i) in items.iter().enumerate() {
                let mut d = FILEDESCRIPTORW::default();
                let name: Vec<u16> = i.rel.encode_utf16().collect();
                if name.len() >= 260 {
                    let _ = GlobalUnlock(h);
                    let _ = GlobalFree(h);
                    log(t("sürükleme: dosya yolu çok uzun", "drag: file path too long"));
                    return Err(E_FAIL.into());
                }
                d.dwFlags = (FD_ATTRIBUTES.0 | FD_PROGRESSUI.0 | FD_UNICODE.0) as u32;
                d.dwFileAttributes = if i.dir { 0x10 } else { 0x80 };
                if !i.dir {
                    d.dwFlags |= FD_FILESIZE.0 as u32;
                    d.nFileSizeHigh = (i.size >> 32) as u32;
                    d.nFileSizeLow = i.size as u32;
                }
                if i.modified != 0 {
                    d.dwFlags |= FD_WRITESTIME.0 as u32;
                    let t = (i.modified + 11_644_473_600) * 10_000_000;
                    d.ftLastWriteTime = FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 };
                }
                let mut buf = [0u16; 260];
                buf[..name.len()].copy_from_slice(&name);
                d.cFileName = buf;
                (p.add(head + n * size_of::<FILEDESCRIPTORW>()) as *mut FILEDESCRIPTORW).write_unaligned(d);
            }
            let _ = GlobalUnlock(h);
            Ok(h)
        }
    }
}

impl IDataObject_Impl for Data_Impl {
    fn GetData(&self, f: *const FORMATETC) -> Result<STGMEDIUM> {
        let f = unsafe { &*f };
        if f.cfFormat == descriptor() && f.tymed & TYMED_HGLOBAL.0 as u32 != 0 {
            return Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: self.descriptors()? },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        if f.cfFormat == contents() && f.tymed & TYMED_ISTREAM.0 as u32 != 0 {
            let items = self.items()?;
            let i = items.get(f.lindex.max(0) as usize).filter(|i| !i.dir).ok_or(Error::from(DV_E_LINDEX))?;
            let rpc = self.hub.rpc().map_err(|_| Error::from(E_FAIL))?;
            let s: IStream = Stream {
                file: Mutex::new(RemoteFile::new(rpc, i.src.clone(), i.size)),
            }
            .into();
            return Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 { pstm: ManuallyDrop::new(Some(s)) },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        Err(DV_E_FORMATETC.into())
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, f: *const FORMATETC) -> HRESULT {
        let f = unsafe { &*f };
        let ok = (f.cfFormat == descriptor() && f.tymed & TYMED_HGLOBAL.0 as u32 != 0)
            || (f.cfFormat == contents() && f.tymed & TYMED_ISTREAM.0 as u32 != 0);
        if ok {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        unsafe { (*out).ptd = std::ptr::null_mut() };
        E_NOTIMPL
    }

    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, dir: u32) -> Result<IEnumFORMATETC> {
        if dir != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        unsafe { SHCreateStdEnumFmtEtc(&[fmt(descriptor(), TYMED_HGLOBAL), fmt(contents(), TYMED_ISTREAM)]) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Option<&IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

/// Büyük dosya kopyalanırken hedef pencere donmasın.
impl IDataObjectAsyncCapability_Impl for Data_Impl {
    fn SetAsyncMode(&self, on: BOOL) -> Result<()> {
        self.is_async.store(on.as_bool(), Ordering::Relaxed);
        Ok(())
    }
    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok(self.is_async.load(Ordering::Relaxed).into())
    }
    fn StartOperation(&self, _: Option<&IBindCtx>) -> Result<()> {
        self.busy.store(true, Ordering::Relaxed);
        Ok(())
    }
    fn InOperation(&self) -> Result<BOOL> {
        Ok(self.busy.load(Ordering::Relaxed).into())
    }
    fn EndOperation(&self, _: HRESULT, _: Option<&IBindCtx>, _: u32) -> Result<()> {
        self.busy.store(false, Ordering::Relaxed);
        Ok(())
    }
}

#[implement(IStream)]
struct Stream {
    file: Mutex<RemoteFile>,
}

impl ISequentialStream_Impl for Stream_Impl {
    fn Read(&self, pv: *mut c_void, cb: u32, got: *mut u32) -> HRESULT {
        let out = unsafe { std::slice::from_raw_parts_mut(pv as *mut u8, cb as usize) };
        let mut f = self.file.lock().unwrap();
        let mut n = 0;
        let r = loop {
            if n == out.len() {
                break S_OK;
            }
            match f.read(&mut out[n..]) {
                Ok(0) => break S_FALSE,
                Ok(k) => n += k,
                Err(e) => {
                    log(&tf!("sürükleme: {e}", "drag: {e}"));
                    break STG_E_READFAULT;
                }
            }
        };
        if !got.is_null() {
            unsafe { *got = n as u32 };
        }
        r
    }
    fn Write(&self, _: *const c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for Stream_Impl {
    fn Seek(&self, by: i64, origin: STREAM_SEEK, out: *mut u64) -> Result<()> {
        let mut f = self.file.lock().unwrap();
        let base = match origin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => f.pos as i64,
            STREAM_SEEK_END => f.size as i64,
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        let to = base.checked_add(by).filter(|t| *t >= 0).ok_or(Error::from(STG_E_INVALIDFUNCTION))?;
        f.seek(to as u64);
        if !out.is_null() {
            unsafe { *out = to as u64 };
        }
        Ok(())
    }
    fn SetSize(&self, _: u64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn CopyTo(&self, to: Option<&IStream>, cb: u64, read: *mut u64, written: *mut u64) -> Result<()> {
        let to = to.ok_or(Error::from(E_POINTER))?;
        let mut f = self.file.lock().unwrap();
        let (mut buf, mut total) = (vec![0u8; 64_000], 0u64);
        while total < cb {
            let want = (cb - total).min(buf.len() as u64) as usize;
            let n = f.read(&mut buf[..want]).map_err(|_| Error::from(STG_E_READFAULT))?;
            if n == 0 {
                break;
            }
            let mut at = 0;
            while at < n {
                let mut k = 0;
                unsafe { to.Write(buf[at..n].as_ptr() as *const c_void, (n - at) as u32, Some(&mut k)).ok()? };
                if k == 0 {
                    return Err(STG_E_MEDIUMFULL.into());
                }
                at += k as usize;
            }
            total += n as u64;
        }
        for p in [read, written] {
            if !p.is_null() {
                unsafe { *p = total };
            }
        }
        Ok(())
    }
    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }
    fn Revert(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Stat(&self, out: *mut STATSTG, _: &STATFLAG) -> Result<()> {
        let s = STATSTG { r#type: STGTY_STREAM.0 as u32, cbSize: self.file.lock().unwrap().size, ..Default::default() };
        unsafe { out.write(s) };
        Ok(())
    }
    fn Clone(&self) -> Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}

#[implement(IDropSource)]
struct Source;

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, esc: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if esc.as_bool() {
            DRAGDROP_S_CANCEL
        } else if keys.0 & (MK_LBUTTON.0 | MK_RBUTTON.0) == 0 {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }
    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

fn data(hub: Arc<Hub>, paths: Vec<String>) -> IDataObject {
    Data { hub, paths, items: Default::default(), is_async: AtomicBool::new(true), busy: Default::default() }.into()
}

/// Öbür PC'deki dosyaları bu PC'nin panosuna koyar; yapıştırılınca kopyalanırlar.
pub fn copy(hub: Arc<Hub>, paths: Vec<String>) -> Res<()> {
    let d = data(hub, paths);
    let mut r = Ok(());
    for _ in 0..10 {
        r = unsafe { OleSetClipboard(&d) };
        if r.is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20)); // pano başka programda
    }
    r.map_err(|e| e.message())
}

/// Seçili uzak dosyaları sürüklemeye başlar; bırakılana kadar bekler.
pub fn start(hub: Arc<Hub>, paths: Vec<String>) {
    let d = data(hub, paths);
    let s: IDropSource = Source.into();
    let mut effect = DROPEFFECT_NONE;
    DRAGGING.store(true, Ordering::Relaxed);
    let _ = unsafe { DoDragDrop(&d, &s, DROPEFFECT_COPY, &mut effect) };
    DRAGGING.store(false, Ordering::Relaxed);
}

/// Pencerenin üzerine sürüklenen dosyalar.
#[implement(IDropTarget)]
struct Target {
    /// Dosya pencereye girdiğinde; buraya bırakılabilir mi?
    enter: Box<dyn Fn() -> bool>,
    dropped: Box<dyn Fn(Vec<PathBuf>)>,
    ok: AtomicBool,
}

fn has_files(d: Option<&IDataObject>) -> bool {
    d.is_some_and(|d| unsafe { d.QueryGetData(&fmt(CF_HDROP.0, TYMED_HGLOBAL)) } == S_OK)
}

fn dropped_files(d: &IDataObject) -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    unsafe {
        let Ok(mut m) = d.GetData(&fmt(CF_HDROP.0, TYMED_HGLOBAL)) else { return vec![] };
        let h = HDROP(m.u.hGlobal.0);
        let v = (0..DragQueryFileW(h, u32::MAX, None))
            .map(|i| {
                let mut b = vec![0u16; DragQueryFileW(h, i, None) as usize + 1];
                let n = DragQueryFileW(h, i, Some(&mut b)) as usize;
                std::ffi::OsString::from_wide(&b[..n]).into()
            })
            .collect();
        ReleaseStgMedium(&mut m);
        v
    }
}

impl Target_Impl {
    fn effect(&self) -> DROPEFFECT {
        if self.ok.load(Ordering::Relaxed) {
            DROPEFFECT_COPY
        } else {
            DROPEFFECT_NONE
        }
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, d: Option<&IDataObject>, _: MODIFIERKEYS_FLAGS, _: &POINTL, e: *mut DROPEFFECT) -> Result<()> {
        let ok = !DRAGGING.load(Ordering::Relaxed) && has_files(d) && (self.enter)();
        self.ok.store(ok, Ordering::Relaxed);
        unsafe { *e = self.effect() };
        Ok(())
    }
    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, _: &POINTL, e: *mut DROPEFFECT) -> Result<()> {
        unsafe { *e = self.effect() };
        Ok(())
    }
    fn DragLeave(&self) -> Result<()> {
        Ok(())
    }
    fn Drop(&self, d: Option<&IDataObject>, _: MODIFIERKEYS_FLAGS, _: &POINTL, e: *mut DROPEFFECT) -> Result<()> {
        unsafe { *e = self.effect() };
        if let (true, Some(d)) = (self.ok.load(Ordering::Relaxed), d) {
            let v = dropped_files(d);
            if !v.is_empty() {
                (self.dropped)(v);
            }
        }
        Ok(())
    }
}

pub fn accept(hwnd: *mut c_void, enter: Box<dyn Fn() -> bool>, dropped: Box<dyn Fn(Vec<PathBuf>)>) -> Res<()> {
    let t: IDropTarget = Target { enter, dropped, ok: AtomicBool::new(false) }.into();
    unsafe { RegisterDragDrop(HWND(hwnd), &t) }.map_err(|e| e.message())
}

pub fn init() {
    let _ = unsafe { OleInitialize(None) };
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Windows'un gördüğü biçimiyle dosyaları okur.
    pub fn read_like_explorer(hub: Arc<Hub>, paths: Vec<String>) -> Vec<(String, Vec<u8>)> {
        let d = data(hub, paths);
        unsafe {
            assert_eq!(d.QueryGetData(&fmt(descriptor(), TYMED_HGLOBAL)), S_OK);
            let mut m = d.GetData(&fmt(descriptor(), TYMED_HGLOBAL)).unwrap();
            let p = GlobalLock(m.u.hGlobal) as *const u8;
            let n = (p as *const u32).read_unaligned() as usize;
            let head = std::mem::offset_of!(FILEGROUPDESCRIPTORW, fgd);
            let all: Vec<FILEDESCRIPTORW> = (0..n)
                .map(|i| (p.add(head + i * size_of::<FILEDESCRIPTORW>()) as *const FILEDESCRIPTORW).read_unaligned())
                .collect();
            let _ = GlobalUnlock(m.u.hGlobal);
            ReleaseStgMedium(&mut m);
            let mut out = vec![];
            for (i, f) in all.iter().enumerate() {
                let name = { f.cFileName };
                let end = name.iter().position(|c| *c == 0).unwrap();
                let name = String::from_utf16_lossy(&name[..end]);
                if f.dwFileAttributes & 0x10 != 0 {
                    out.push((name, vec![]));
                    continue;
                }
                let mut fe = fmt(contents(), TYMED_ISTREAM);
                fe.lindex = i as i32;
                let mut m = d.GetData(&fe).unwrap();
                let s = (*m.u.pstm).clone().unwrap();
                let mut body = vec![];
                loop {
                    let (mut b, mut k) = (vec![0u8; 100_000], 0u32);
                    s.Read(b.as_mut_ptr() as *mut c_void, b.len() as u32, Some(&mut k)).ok().unwrap();
                    if k == 0 {
                        break;
                    }
                    body.extend(&b[..k as usize]);
                }
                ReleaseStgMedium(&mut m);
                out.push((name, body));
            }
            out
        }
    }
}
