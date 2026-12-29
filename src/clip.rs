//! Yazı ve dosya panosu. Kendi iş parçacığında çalışır: pano bazen yavaş açılır ve
//! fareyi bekletmemelidir. Kopyalanan yazının içeriği hiçbir zaman günlüğe yazılmaz.

use crate::lang::t;
use crate::files::Hub;
use crate::{drag, log};
use crate::net::{Net, MAX_CLIP};
use std::cell::RefCell;
use std::mem::zeroed;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::Shell::DragQueryFileW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const WM_INCOMING: u32 = WM_APP + 1;

/// Öbür PC'de kopyalanan.
pub enum Item {
    Text(String),
    /// Oradaki yollar.
    Files(Vec<String>),
}

struct State {
    net: Net,
    hub: Arc<Hub>,
    incoming: Receiver<Item>,
    /// Son gönderilen dosyalar: Gezgin tek kopyalamayı birkaç kez bildirir.
    files: Option<(Vec<PathBuf>, Instant)>,
    /// Son gönderilen veya alınan; aynı yazı ikinci kez gitmesin.
    last: String,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Öbür PC'den gelen yazıyı pano iş parçacığına iletir.
#[derive(Clone)]
pub struct Inbox {
    tx: Arc<Mutex<Sender<Item>>>,
    hwnd: isize,
}

impl Inbox {
    pub fn put(&self, s: Item) {
        let _ = self.tx.lock().unwrap().send(s);
        unsafe { PostMessageW(self.hwnd as HWND, WM_INCOMING, 0, 0) };
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

struct Open;

impl Open {
    /// Pano o an başka bir programdaysa kısa süre bekler.
    fn new(h: HWND) -> Option<Open> {
        for _ in 0..10 {
            if unsafe { OpenClipboard(h) } != 0 {
                return Some(Open);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

/// Parola yöneticileri kopyaladıkları parolayı bu biçimlerle işaretler; onları gönderme.
fn is_private() -> bool {
    unsafe {
        let has = |n: &str| IsClipboardFormatAvailable(RegisterClipboardFormatW(wide(n).as_ptr())) != 0;
        if has("ExcludeClipboardContentFromMonitorProcessing") || has("Clipboard Viewer Ignore") {
            return true;
        }
        ["CanIncludeInClipboardHistory", "CanUploadToCloudClipboard"].iter().any(|n| {
            let h = GetClipboardData(RegisterClipboardFormatW(wide(n).as_ptr()));
            if h.is_null() || GlobalSize(h) < 4 {
                return false;
            }
            let p = GlobalLock(h) as *const u32;
            if p.is_null() {
                return false;
            }
            let v = p.read_unaligned();
            GlobalUnlock(h);
            v == 0
        })
    }
}

fn read(h: HWND) -> Option<String> {
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
            return None;
        }
        let _open = Open::new(h)?;
        if is_private() {
            return None;
        }
        let data = GetClipboardData(CF_UNICODETEXT);
        if data.is_null() {
            return None;
        }
        let p = GlobalLock(data) as *const u16;
        if p.is_null() {
            return None;
        }
        let all = std::slice::from_raw_parts(p, GlobalSize(data) / 2);
        let end = all.iter().position(|&c| c == 0).unwrap_or(all.len());
        let s = String::from_utf16_lossy(&all[..end]);
        GlobalUnlock(data);
        (!s.is_empty()).then_some(s)
    }
}

/// Kopyalanan dosyaların yolları.
fn read_files(h: HWND) -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    unsafe {
        if IsClipboardFormatAvailable(CF_HDROP) == 0 {
            return vec![];
        }
        let Some(_open) = Open::new(h) else { return vec![] };
        let d = GetClipboardData(CF_HDROP);
        if d.is_null() || is_private() {
            return vec![];
        }
        (0..DragQueryFileW(d, u32::MAX, null_mut(), 0))
            .map(|i| {
                let mut b = vec![0u16; DragQueryFileW(d, i, null_mut(), 0) as usize + 1];
                let n = DragQueryFileW(d, i, b.as_mut_ptr(), b.len() as u32) as usize;
                std::ffi::OsString::from_wide(&b[..n]).into()
            })
            .collect()
    }
}

/// Panodakini biz mi koyduk? (Dosyalarda pano sahibi OLE'nin kendi penceresidir.)
fn ours() -> bool {
    let mut p = 0;
    unsafe {
        GetWindowThreadProcessId(GetClipboardOwner(), &mut p);
        p == GetCurrentProcessId()
    }
}

fn write(h: HWND, s: &str) -> bool {
    let w = wide(s);
    unsafe {
        let Some(_open) = Open::new(h) else { return false };
        let mem = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2);
        if mem.is_null() {
            return false;
        }
        let p = GlobalLock(mem) as *mut u16;
        if p.is_null() {
            GlobalFree(mem);
            return false;
        }
        std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
        GlobalUnlock(mem);
        EmptyClipboard();
        if SetClipboardData(CF_UNICODETEXT, mem).is_null() {
            GlobalFree(mem);
            return false;
        }
        true // bellek artık Windows'un
    }
}

fn with_state(f: impl FnOnce(&mut State)) {
    STATE.with(|s| {
        if let Ok(mut s) = s.try_borrow_mut() {
            if let Some(s) = s.as_mut() {
                f(s)
            }
        }
    });
}

unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_CLIPBOARDUPDATE => {
            if !ours() {
                with_state(|s| {
                    let files = read_files(h);
                    if !files.is_empty() {
                        let again = |(f, t): &(Vec<PathBuf>, Instant)| *f == files && t.elapsed() < Duration::from_secs(1);
                        if !s.files.as_ref().is_some_and(again) {
                            s.files = Some((files.clone(), Instant::now()));
                            s.last.clear();
                            let hub = s.hub.clone();
                            std::thread::spawn(move || {
                                if let Err(e) = hub.share_clip(&files) {
                                    log(&tf!("pano: dosyalar gönderilemedi: {e}", "clipboard: could not send files: {e}"));
                                }
                            });
                        }
                        return;
                    }
                    let Some(text) = read(h) else { return };
                    if text == s.last {
                        return;
                    }
                    if text.len() > MAX_CLIP {
                        log(t("pano: yazı çok uzun, gönderilmedi", "clipboard: text too long, not sent"));
                        return;
                    }
                    s.net.send_clip(&text);
                    s.last = text;
                });
            }
            0
        }
        WM_INCOMING => {
            with_state(|s| {
                // Birden çok geldiyse yalnızca sonuncusu önemli.
                match s.incoming.try_iter().last() {
                    Some(Item::Text(text)) => {
                        if write(h, &text) {
                            s.last = text;
                        } else {
                            log(t("pano: gelen yazı yazılamadı", "clipboard: could not store the received text"));
                        }
                    }
                    Some(Item::Files(v)) => {
                        s.last.clear();
                        if let Err(e) = drag::copy(s.hub.clone(), v) {
                            log(&tf!("pano: gelen dosyalar konamadı: {e}", "clipboard: could not store the received files: {e}"));
                        }
                    }
                    None => {}
                }
            });
            0
        }
        _ => DefWindowProcW(h, m, w, l),
    }
}

unsafe fn window() -> HWND {
    let inst = GetModuleHandleW(null());
    let class = wide("YanyanaPano");
    let mut wc: WNDCLASSW = zeroed();
    wc.lpfnWndProc = Some(proc);
    wc.hInstance = inst;
    wc.lpszClassName = class.as_ptr();
    RegisterClassW(&wc);
    CreateWindowExW(0, class.as_ptr(), null(), 0, 0, 0, 0, 0, HWND_MESSAGE, null_mut(), inst, null())
}

/// Panoyu izlemeye başlar. `net` sonradan verilir çünkü `net` de gelen kutusuna ihtiyaç duyar.
pub fn start() -> Option<(Inbox, Sender<(Net, Arc<Hub>)>)> {
    let (tx, incoming) = channel();
    let (net_tx, net_rx) = channel::<(Net, Arc<Hub>)>();
    let (ready_tx, ready) = channel();
    std::thread::spawn(move || unsafe {
        drag::init();
        let h = window();
        let _ = ready_tx.send(h as isize);
        let Ok((net, hub)) = net_rx.recv() else { return };
        STATE.with(|s| *s.borrow_mut() = Some(State { net, hub, incoming, files: None, last: String::new() }));
        if AddClipboardFormatListener(h) == 0 {
            log(t("pano izlenemedi", "could not watch the clipboard"));
        }
        let mut m: MSG = zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&m);
        }
    });
    let hwnd = ready.recv().ok().filter(|h| *h != 0)?;
    Some((Inbox { tx: Arc::new(Mutex::new(tx)), hwnd }, net_tx))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gerçek panoyu kullanır, bu yüzden yalnızca istenince çalışır. Önceki yazıyı geri koyar.
    #[test]
    #[ignore]
    fn real_clipboard_roundtrip() {
        unsafe {
            let h = window();
            let old = read(h);
            if old.is_none() && CountClipboardFormats() != 0 {
                println!("ATLANDI: panoda yazı dışında bir şey var");
                return;
            }
            let text = "ğüşıöç İĞ @ € 😀\r\nikinci satır";
            assert!(write(h, text));
            let got = read(h);
            match old {
                Some(o) => assert!(write(h, &o)),
                None => {
                    let _o = Open::new(h);
                    EmptyClipboard();
                }
            }
            assert_eq!(got.as_deref(), Some(text));
            println!("DENENDI");
        }
    }
}
