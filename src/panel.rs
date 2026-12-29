//! Yanyana penceresi: durum, pencereler ve öbür PC'nin dosyaları. Ekranın kenarında
//! hiçbir şey durmaz; pencere saatin yanındaki simgeden açılır.
//! Kendi iş parçacığında çalışır; ağ işleri de ayrı parçacıklarda yapılır.

use crate::lang::t;
use crate::engine::Side;
use crate::files::{Answer, Copied, Entry, Hub, Res};
use crate::look::*;
use crate::video::{windows_list, Video};
use crate::{drag, log};
use std::cell::RefCell;
use std::collections::{BTreeSet, VecDeque};
use std::mem::{size_of, zeroed};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const WM_UI: u32 = WM_APP + 1;
const WM_TOGGLE: u32 = WM_APP + 2;
/// Canlandırma ve pencere listesini tazeleme zamanlayıcıları.
const T_ANIM: usize = 1;
const T_LIST: usize = 2;
const SIDEBAR: f32 = 208.0;
const ROW: f32 = 42.0;

const DOWNLOADS: GUID = GUID::from_u128(0x374de290_123f_4565_9164_39c4925e467b);
const DESKTOP: GUID = GUID::from_u128(0xb4bfcc3a_db2c_424c_b029_7fe99a87c641);
const DOCUMENTS: GUID = GUID::from_u128(0xfdd39ad0_238f_46af_adb4_6c85480369c7);

enum Ui {
    Link(bool),
    Listing { token: u32, path: Option<String>, res: Res<Vec<Entry>> },
    Progress { done: u64, total: u64 },
    Finished { text: String, refresh: bool },
}

/// Diğer iş parçacıklarından pencereye haber göndermek için.
#[derive(Clone, Default)]
struct Post {
    queue: Arc<Mutex<VecDeque<Ui>>>,
    hwnd: Arc<AtomicIsize>,
}

impl Post {
    fn send(&self, m: Ui) {
        self.queue.lock().unwrap().push_back(m);
        let h = self.hwnd.load(Ordering::SeqCst);
        if h != 0 {
            unsafe { PostMessageW(h as HWND, WM_UI, 0, 0) };
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Page {
    Home,
    Windows,
    Files,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Act {
    Nav(Page),
    Back,
    Refresh,
    Copy,
    Row(usize),
    /// Bu PC'deki pencereyi öbür PC'ye gönder.
    Give(isize),
    /// Canlı pencereyi kendi PC'sine döndür (gösterim, bu PC'nin mi).
    Return(u8, bool),
}

struct Panel {
    hub: Arc<Hub>,
    video: Arc<Video>,
    post: Post,
    side: Side,
    hwnd: HWND,
    canvas: Option<Canvas>,
    page: Page,
    /// Son çizimdeki tıklanabilir alanlar.
    hits: Vec<(R, Act)>,
    mouse: Option<(f32, f32)>,
    hot: Vec<(Act, f32)>,
    /// Sayfa açılış canlandırması, 0..1.
    enter: f32,
    scroll: f32,
    scroll_to: f32,
    max_scroll: f32,
    picked: BTreeSet<usize>,
    anchor: usize,
    /// Basılan satır ve yeri; sürükleme buradan başlar.
    press: Option<(usize, f32, f32)>,
    windows: Vec<(isize, String)>,
    /// `None`: klasör seçme ekranı.
    path: Option<String>,
    roots: Vec<Entry>,
    entries: Vec<Entry>,
    token: u32,
    busy: bool,
    progress: f32,
    linked: bool,
    status: String,
}

thread_local! {
    static PANEL: RefCell<Option<Panel>> = const { RefCell::new(None) };
}

/// İç içe Windows çağrılarında pencere zaten kullanımdaysa sessizce atlar.
fn with<R>(f: impl FnOnce(&mut Panel) -> R) -> Option<R> {
    PANEL.with(|p| p.try_borrow_mut().ok().and_then(|mut p| p.as_mut().map(f)))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn known(id: &GUID) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    unsafe {
        let mut p = null_mut();
        let ok = SHGetKnownFolderPath(id, 0, null_mut(), &mut p) == 0;
        let r = ok.then(|| {
            let n = (0..).take_while(|i| *p.add(*i) != 0).count();
            std::ffi::OsString::from_wide(std::slice::from_raw_parts(p, n)).into()
        });
        CoTaskMemFree(p as *const _);
        r
    }
}

/// Öbür PC'nin görebileceği klasörler.
pub fn roots() -> Vec<(String, PathBuf)> {
    let mut v: Vec<(String, PathBuf)> = [(t("Masaüstü", "Desktop"), &DESKTOP), (t("İndirilenler", "Downloads"), &DOWNLOADS), (t("Belgeler", "Documents"), &DOCUMENTS)]
        .into_iter()
        .filter_map(|(n, id)| Some((n.to_string(), known(id)?)))
        .collect();
    let d = PathBuf::from("D:\\");
    if d.is_dir() {
        v.push((t("D sürücüsü", "Drive D").into(), d));
    }
    v
}

fn human(n: u64) -> String {
    let mut v = n as f64;
    let local = |s: String| if crate::lang::en() { s } else { s.replace('.', ",") };
    for u in ["B", "KB", "MB", "GB"] {
        if v < 1024.0 {
            return if u == "B" { format!("{n} B") } else { local(format!("{v:.1} {u}")) };
        }
        v /= 1024.0;
    }
    local(format!("{v:.1} TB"))
}

fn ask(names: &[String]) -> Answer {
    let mut s = tf!("Hedefte aynı isimde {} dosya var:\n\n", "{} files with the same name already exist:\n\n", names.len());
    names.iter().take(8).for_each(|n| s += &format!("{n}\n"));
    if names.len() > 8 {
        s += "...\n";
    }
    s += t("\nEvet: üzerine yaz\nHayır: bunları atla, diğerlerini kopyala\nİptal: hiçbirini kopyalama", "\nYes: overwrite\nNo: skip these and copy the rest\nCancel: copy nothing");
    let f = MB_YESNOCANCEL | MB_ICONWARNING | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND;
    match unsafe { MessageBoxW(null_mut(), wide(&s).as_ptr(), wide("Yanyana").as_ptr(), f) } {
        IDYES => Answer::Overwrite,
        IDNO => Answer::Skip,
        _ => Answer::Cancel,
    }
}

fn report(r: Res<Copied>) -> String {
    match r {
        Ok(c) if c.skipped > 0 => tf!("{} dosya kopyalandı, {} atlandı", "{} files copied, {} skipped", c.files, c.skipped),
        Ok(c) => tf!("{} dosya kopyalandı", "{} files copied", c.files),
        Err(e) => tf!("Kopyalanmadı: {e}", "Not copied: {e}"),
    }
}

/// Dosya türüne göre simge ve renk.
fn face(e: &Entry) -> (char, u32) {
    if e.dir {
        return ('\u{E8B7}', ACCENT);
    }
    let ext = e.name.rsplit_once('.').map(|x| x.1.to_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "heic" => ('\u{E91B}', 0x85b7eb),
        "mp4" | "mkv" | "mov" | "avi" | "webm" => ('\u{E714}', 0xafa9ec),
        "mp3" | "wav" | "flac" | "ogg" | "m4a" => ('\u{E8D6}', 0xed93b1),
        "zip" | "rar" | "7z" => ('\u{F012}', WARN),
        "exe" | "msi" => ('\u{ECAA}', DIM),
        "pdf" | "doc" | "docx" | "txt" | "md" | "xlsx" | "pptx" => ('\u{E8A5}', 0xf0997b),
        _ => ('\u{E7C3}', DIM),
    }
}

impl Panel {
    /// Bir klasörü arka planda açar. `None`: klasör seçme ekranı.
    fn go(&mut self, path: Option<String>) {
        self.token += 1;
        let (token, hub, post) = (self.token, self.hub.clone(), self.post.clone());
        std::thread::spawn(move || {
            let res = hub.rpc().and_then(|r| match &path {
                Some(p) => r.list(p),
                None => r.roots(),
            });
            post.send(Ui::Listing { token, path, res });
        });
    }

    fn up(&mut self) {
        let Some(p) = &self.path else { return };
        let to = if self.roots.iter().any(|r| r.path == *p) {
            None
        } else {
            std::path::Path::new(p).parent().and_then(|p| p.to_str()).map(String::from)
        };
        self.go(to);
    }

    fn selected(&self) -> Vec<String> {
        self.picked.iter().filter_map(|i| self.entries.get(*i)).map(|e| e.path.clone()).collect()
    }

    fn handle(&mut self, m: Ui) {
        match m {
            Ui::Link(up) => {
                self.linked = up;
                if up {
                    let p = self.path.clone();
                    self.go(p);
                }
            }
            Ui::Listing { token, .. } if token != self.token => {}
            Ui::Listing { path, res, .. } => match res {
                Ok(v) => {
                    if path.is_none() {
                        self.roots = v.clone();
                    }
                    if path != self.path {
                        (self.scroll, self.scroll_to) = (0.0, 0.0);
                        self.enter = 0.0;
                    }
                    self.entries = v;
                    self.path = path;
                    self.picked.clear();
                    self.anchor = 0;
                    if !self.busy {
                        self.status.clear();
                    }
                }
                Err(e) => self.status = tf!("Açılamadı: {e}", "Could not open: {e}"),
            },
            Ui::Progress { done, total } => {
                self.progress = if total == 0 { 0.0 } else { done as f32 / total as f32 };
                self.status = tf!("Kopyalanıyor: {} / {}", "Copying: {} / {}", human(done), human(total));
            }
            Ui::Finished { text, refresh } => {
                self.busy = false;
                if refresh && self.linked {
                    let p = self.path.clone();
                    self.go(p);
                }
                self.status = text;
            }
        }
        self.wake();
    }

    /// Kopyalamayı arka planda başlatır; aynı anda tek kopyalama yapılır.
    fn work(&mut self, refresh: bool, job: impl FnOnce(&Hub, &dyn Fn(u64, u64)) -> Res<Copied> + Send + 'static) {
        if self.busy {
            self.status = t("Önceki kopyalama sürüyor", "The previous copy is still running").into();
            return;
        }
        self.busy = true;
        self.progress = 0.0;
        self.status = t("Hazırlanıyor...", "Preparing...").into();
        let (hub, post) = (self.hub.clone(), self.post.clone());
        std::thread::spawn(move || {
            let r = job(&hub, &|done, total| post.send(Ui::Progress { done, total }));
            if let Err(e) = &r {
                log(&tf!("dosya: {e}", "files: {e}"));
            }
            post.send(Ui::Finished { text: report(r), refresh });
        });
    }

    fn copy_here(&mut self) {
        let paths = self.selected();
        let Some(dest) = known(&DOWNLOADS).filter(|_| !paths.is_empty()) else { return };
        self.work(false, move |h, p| h.download(&paths, &dest, ask, p));
    }

    fn dropped(&mut self, files: Vec<PathBuf>) {
        let Some(dest) = self.path.clone() else { return };
        self.work(true, move |h, p| h.upload(&files, &dest, ask, p));
        self.wake();
    }

    /// Yeniden çizdirir ve gerekirse canlandırmayı başlatır.
    fn wake(&self) {
        unsafe {
            InvalidateRect(self.hwnd, null(), 0);
            SetTimer(self.hwnd, T_ANIM, 15, None);
        }
    }

    fn hovered(&self) -> Option<Act> {
        let (x, y) = self.mouse?;
        self.hits.iter().rev().find(|h| h.0.has(x, y)).map(|h| h.1)
    }

    /// Canlandırmaları bir adım ilerletir; hareket bittiyse zamanlayıcıyı durdurur.
    fn step(&mut self) {
        let over = self.hovered();
        if let Some(a) = over.filter(|a| !self.hot.iter().any(|h| h.0 == *a)) {
            self.hot.push((a, 0.0));
        }
        let mut moving = false;
        for (a, v) in &mut self.hot {
            let to = if Some(*a) == over { 1.0 } else { 0.0 };
            moving |= (to - *v).abs() > 0.01;
            *v += (to - *v) * 0.3;
        }
        self.hot.retain(|h| h.1 > 0.01 || Some(h.0) == over);
        moving |= self.enter < 0.99 || (self.scroll - self.scroll_to).abs() > 0.3;
        self.enter += (1.0 - self.enter) * 0.22;
        self.scroll += (self.scroll_to - self.scroll) * 0.35;
        if !moving {
            (self.enter, self.scroll) = (1.0, self.scroll_to);
            unsafe { KillTimer(self.hwnd, T_ANIM) };
        }
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
    }

    fn heat(&self, a: Act) -> f32 {
        self.hot.iter().find(|h| h.0 == a).map_or(0.0, |h| h.1)
    }

    fn scroll_by(&mut self, d: f32) {
        self.scroll_to = (self.scroll_to + d).clamp(0.0, self.max_scroll);
        self.wake();
    }

    fn open_page(&mut self, p: Page) {
        if self.page != p {
            self.page = p;
            self.enter = 0.0;
            (self.scroll, self.scroll_to) = (0.0, 0.0);
        }
        self.windows = windows_list();
        self.wake();
    }

    fn click(&mut self, a: Act) {
        match a {
            Act::Nav(p) => self.open_page(p),
            Act::Back => self.up(),
            Act::Refresh => {
                let p = self.path.clone();
                self.go(p)
            }
            Act::Copy if self.busy => self.hub.cancel.store(true, Ordering::SeqCst),
            Act::Copy => self.copy_here(),
            Act::Give(h) => self.video.give(h, None),
            Act::Return(no, given) => self.video.send_home(no, given),
            Act::Row(_) => {}
        }
        self.wake();
    }

    fn pick(&mut self, i: usize, ctrl: bool, shift: bool) {
        if shift {
            self.picked = (i.min(self.anchor)..=i.max(self.anchor)).collect();
            return;
        }
        self.anchor = i;
        if !ctrl {
            self.picked.clear();
        }
        if !self.picked.remove(&i) {
            self.picked.insert(i);
        }
    }

    fn open_row(&mut self, i: usize) {
        if let Some(e) = self.entries.get(i).filter(|e| e.dir) {
            let p = e.path.clone();
            self.go(Some(p));
        }
    }

    fn arrow(&mut self, d: isize) {
        if self.page != Page::Files || self.entries.is_empty() {
            return;
        }
        let last = self.entries.len() as isize - 1;
        let i = if self.picked.is_empty() { 0 } else { (self.anchor as isize + d).clamp(0, last) as usize };
        self.pick(i, false, false);
        let (top, view) = (i as f32 * ROW, self.entries.len() as f32 * ROW - self.max_scroll);
        self.scroll_to = self.scroll_to.clamp((top + ROW - view).max(0.0), top).clamp(0.0, self.max_scroll);
    }

    fn button(&mut self, c: &Canvas, b: R, icon: char, s: &str, a: Act, main: bool, on: bool) {
        let h = if on { self.heat(a) } else { 0.0 };
        let (back, ink) = match (on, main) {
            (false, _) => (CARD, 0x566176),
            (_, true) => (mix(ACCENT, 0x8fe3c6, h), 0x06241c),
            _ => (mix(CARD, HOVER, h), TEXT),
        };
        c.fill(b, 8.0, back);
        if !main || !on {
            c.stroke(b, 8.0, LINE, 1.0);
        }
        if s.is_empty() {
            c.icon(icon, b, Font::Icon, ink);
        } else {
            c.icon(icon, r(b.x + 10.0, b.y, 20.0, b.h), Font::Icon, ink);
            c.text(s, r(b.x + 38.0, b.y, b.w - 46.0, b.h), Font::Bold, ink, Align::Left);
        }
        if on {
            self.hits.push((b, a));
        }
    }

    fn sidebar(&mut self, c: &Canvas, h: f32) {
        c.fill(r(0.0, 0.0, SIDEBAR, h), 0.0, SIDE);
        c.fill(r(20.0, 20.0, 34.0, 34.0), 9.0, ACCENT);
        for x in [25.5, 39.0] {
            c.fill(r(x, 29.0, 9.5, 16.0), 2.0, 0x07251e);
        }
        c.fill(r(34.0, 35.0, 6.0, 3.5), 0.0, 0x07251e);
        c.text("Yanyana", r(64.0, 20.0, 130.0, 34.0), Font::Bold, TEXT, Align::Left);
        let items = [
            (Page::Home, '\u{E80F}', t("Genel", "Home")),
            (Page::Windows, '\u{E737}', t("Pencereler", "Windows")),
            (Page::Files, '\u{E8B7}', t("Dosyalar", "Files")),
        ];
        for (i, (p, icon, name)) in items.into_iter().enumerate() {
            let (b, a) = (r(12.0, 78.0 + i as f32 * 44.0, SIDEBAR - 24.0, 40.0), Act::Nav(p));
            let on = self.page == p;
            c.fill(b, 8.0, if on { DEEP } else { mix(SIDE, HOVER, self.heat(a)) });
            let ink = if on { SOFT } else { mix(DIM, TEXT, self.heat(a)) };
            c.icon(icon, r(b.x + 10.0, b.y, 22.0, b.h), Font::Icon, ink);
            c.text(name, r(b.x + 44.0, b.y, b.w - 50.0, b.h), Font::Body, ink, Align::Left);
            self.hits.push((b, a));
        }
        let b = r(12.0, h - 52.0, SIDEBAR - 24.0, 40.0);
        let (dot, s) = if self.linked { (ACCENT, t("Bağlı", "Connected")) } else { (WARN, t("Bağlantı bekleniyor", "Waiting for connection")) };
        c.fill(b, 8.0, CARD);
        c.fill(r(b.x + 14.0, b.y + 16.0, 8.0, 8.0), 4.0, dot);
        c.text(s, r(b.x + 32.0, b.y, b.w - 40.0, b.h), Font::Small, TEXT, Align::Left);
    }

    /// Sıradaki liste satırlarını çizer; kaydırmayı ve kaydırma çubuğunu yönetir.
    fn list(&mut self, c: &Canvas, b: R, n: usize, mut row: impl FnMut(&mut Self, usize, R)) {
        self.max_scroll = (n as f32 * ROW - b.h).max(0.0);
        self.scroll_to = self.scroll_to.min(self.max_scroll);
        self.scroll = self.scroll.min(self.max_scroll);
        c.clip(b, || {
            let first = (self.scroll / ROW) as usize;
            for i in first..n.min(first + (b.h / ROW) as usize + 2) {
                row(self, i, r(b.x, b.y + i as f32 * ROW - self.scroll, b.w - 10.0, ROW - 2.0));
            }
            if self.max_scroll > 0.0 {
                let h = (b.h * b.h / (n as f32 * ROW)).max(28.0);
                let y = b.y + (b.h - h) * self.scroll / self.max_scroll;
                c.fill(r(b.x + b.w - 5.0, y, 4.0, h), 2.0, 0x3b465e);
            }
        });
    }

    fn empty(&self, c: &Canvas, b: R, icon: char, s: &str) {
        let y = b.y + b.h / 2.0;
        c.icon(icon, r(b.x, y - 52.0, b.w, 44.0), Font::Big, 0x4a566e);
        c.text(s, r(b.x, y, b.w, 24.0), Font::Body, DIM, Align::Center);
    }

    fn home(&mut self, c: &Canvas, b: R) {
        c.text(t("Genel", "Home"), r(b.x, b.y, b.w, 34.0), Font::Title, TEXT, Align::Left);
        let k = r(b.x, b.y + 50.0, b.w, 200.0);
        c.card(k);
        let live = self.video.status();
        let (mw, mh) = (170.0, 104.0);
        let (mid, y) = (k.x + k.w / 2.0, k.y + 30.0);
        let (link, gap) = (if self.linked { ACCENT } else { 0x4a566e }, 74.0);
        c.fill(r(mid - gap / 2.0, y + mh / 2.0 - 1.5, gap, 3.0), 1.5, link);
        c.fill(r(mid - 15.0, y + mh / 2.0 - 15.0, 30.0, 30.0), 15.0, if self.linked { DEEP } else { HOVER });
        c.icon(if self.linked { '\u{E71B}' } else { '\u{E9CE}' }, r(mid - 15.0, y + mh / 2.0 - 15.0, 30.0, 30.0), Font::Icon, link);
        let left_is_other = self.side == Side::Left;
        for left in [true, false] {
            let x = if left { mid - gap / 2.0 - mw } else { mid + gap / 2.0 };
            let m = r(x, y, mw, mh);
            let other = left == left_is_other;
            c.fill(m, 10.0, 0x202a3d);
            c.stroke(m, 10.0, if other && !self.linked { LINE } else { 0x4f9f88 }, 1.5);
            let shown_here = live.iter().any(|l| l.given == other);
            if shown_here {
                let w = r(m.x + 24.0, m.y + 20.0, mw - 48.0, mh - 40.0);
                c.fill(w, 5.0, BG);
                c.fill(r(w.x, w.y, w.w, 11.0), 5.0, ACCENT);
            }
            let name = if other { t("Öbür PC", "Other PC") } else { t("Bu PC", "This PC") };
            c.text(name, r(m.x, m.y + mh + 8.0, mw, 22.0), Font::Small, DIM, Align::Center);
        }
        let list = r(b.x, k.y + k.h + 14.0, b.w, 3.0 * 46.0 + 12.0);
        c.card(list);
        let win = match &live[..] {
            [] => t("Yok", "None").into(),
            [l] if l.given => tf!("{} öbür PC'de", "{} on the other PC", l.title),
            [l] => tf!("{} bu PC'de", "{} on this PC", l.title),
            v => {
                let n = v.iter().filter(|l| l.given).count();
                tf!("{n} öbür PC'de, {} bu PC'de", "{n} on the other PC, {} on this PC", v.len() - n)
            }
        };
        let state = if self.linked { t("Çalışıyor", "On") } else { t("Bekliyor", "Waiting") }.to_string();
        let rows = [
            ('\u{E962}', t("Fare ve klavye", "Mouse and keyboard"), state.clone()),
            ('\u{E77F}', t("Ortak pano", "Shared clipboard"), state),
            ('\u{E737}', t("Canlı pencere", "Live windows"), win),
        ];
        for (i, (icon, a, v)) in rows.into_iter().enumerate() {
            let l = r(list.x + 16.0, list.y + 6.0 + i as f32 * 46.0, list.w - 32.0, 46.0);
            c.icon(icon, r(l.x, l.y, 22.0, l.h), Font::Icon, ACCENT);
            c.text(a, r(l.x + 36.0, l.y, 160.0, l.h), Font::Body, TEXT, Align::Left);
            c.text(&v, r(l.x + 200.0, l.y, l.w - 200.0, l.h), Font::Body, DIM, Align::Right);
        }
        let tip = t("Pencereyi başlığından tutup öbür ekrana doğru iterek geçirin. Fare takılırsa: Ctrl+Alt+Home", "Grab a window by its title and push it to the other screen. If the mouse gets stuck: Ctrl+Alt+Home");
        c.text(tip, r(b.x + 4.0, list.y + list.h + 10.0, b.w - 8.0, 22.0), Font::Small, DIM, Align::Left);
    }

    fn windows(&mut self, c: &Canvas, b: R) {
        c.text(t("Pencereler", "Windows"), r(b.x, b.y, b.w, 34.0), Font::Title, TEXT, Align::Left);
        let live = self.video.status();
        let mut top = b.y + 50.0;
        // Altta gönderme listesine de yer kalsın.
        let (tall, gap) = if live.len() > 2 { (46.0, 6.0) } else { (60.0, 8.0) };
        let most = ((b.h - 50.0 - 130.0) / (tall + gap)) as usize;
        for l in live.iter().take(most) {
            let k = r(b.x, top, b.w, tall);
            c.fill(k, 12.0, DEEP);
            c.icon('\u{E737}', r(k.x + 16.0, k.y, 24.0, k.h), Font::Icon, SOFT);
            let y = k.y + (tall - 40.0) / 2.0;
            c.text(&l.title, r(k.x + 54.0, y, k.w - 230.0, 22.0), Font::Bold, TEXT, Align::Left);
            let (s, act) = if l.given { (t("Öbür PC'de gösteriliyor", "Shown on the other PC"), t("Geri al", "Take back")) } else { (t("Öbür PC'den geldi", "From the other PC"), t("Geri gönder", "Send back")) };
            let s = if l.ms > 0 { tf!("{s}, gecikme {} ms", "{s}, {} ms delay", l.ms) } else { s.to_string() };
            c.text(&s, r(k.x + 54.0, y + 20.0, k.w - 230.0, 20.0), Font::Small, SOFT, Align::Left);
            self.button(c, r(k.x + k.w - 156.0, k.y + tall / 2.0 - 17.0, 140.0, 34.0), '\u{E7A7}', act, Act::Return(l.no, l.given), true, true);
            top += tall + gap;
        }
        top += 6.0;
        let k = r(b.x, top, b.w, b.y + b.h - top);
        c.card(k);
        let l = k.inset(8.0);
        let list = std::mem::take(&mut self.windows);
        if !self.linked {
            self.empty(c, k, '\u{E839}', t("Öbür PC bağlanınca pencereleri buradan gönderebilirsiniz", "You can send windows from here once the other PC connects"));
        } else if list.is_empty() {
            self.empty(c, k, '\u{E737}', t("Açık pencere yok", "No open windows"));
        } else {
            self.list(c, l, list.len(), |p, i, q| {
                let (h, name) = &list[i];
                c.icon('\u{E737}', r(q.x + 10.0, q.y, 22.0, q.h), Font::Icon, DIM);
                c.text(name, r(q.x + 46.0, q.y, q.w - 180.0, q.h), Font::Body, TEXT, Align::Left);
                p.button(c, r(q.x + q.w - 118.0, q.y + 4.0, 112.0, q.h - 8.0), '\u{E724}', t("Gönder", "Send"), Act::Give(*h), false, true);
            });
        }
        self.windows = list;
    }

    fn files(&mut self, c: &Canvas, b: R) {
        let inside = self.path.is_some();
        self.button(c, r(b.x, b.y, 36.0, 34.0), '\u{E72B}', "", Act::Back, false, self.linked && inside);
        let name = match &self.path {
            None => t("Öbür PC'nin dosyaları", "The other PC's files").to_string(),
            Some(p) => match self.roots.iter().find(|r| r.path == *p) {
                Some(r) => r.name.clone(),
                None => p.rsplit('\\').next().unwrap_or(p).to_string(),
            },
        };
        c.text(&name, r(b.x + 48.0, b.y, b.w - 96.0, 34.0), Font::Title, TEXT, Align::Left);
        self.button(c, r(b.x + b.w - 36.0, b.y, 36.0, 34.0), '\u{E72C}', "", Act::Refresh, false, self.linked);
        let k = r(b.x, b.y + 50.0, b.w, b.h - 50.0 - 54.0);
        c.card(k);
        let list = std::mem::take(&mut self.entries);
        if !self.linked {
            self.empty(c, k, '\u{E839}', t("Öbür PC bağlı değil", "The other PC is not connected"));
        } else if list.is_empty() {
            self.empty(c, k, '\u{E8B7}', t("Klasör boş. Dosyaları buraya bırakabilirsiniz", "This folder is empty. You can drop files here"));
        } else {
            self.list(c, k.inset(8.0), list.len(), |p, i, q| {
                let (e, a) = (&list[i], Act::Row(i));
                let on = p.picked.contains(&i);
                c.fill(q, 8.0, if on { DEEP } else { mix(CARD, HOVER, p.heat(a)) });
                let (icon, ink) = face(e);
                c.icon(icon, r(q.x + 10.0, q.y, 24.0, q.h), Font::Icon, ink);
                c.text(&e.name, r(q.x + 46.0, q.y, q.w - 170.0, q.h), Font::Body, if on { SOFT } else { TEXT }, Align::Left);
                if e.dir {
                    c.icon('\u{E76C}', r(q.x + q.w - 30.0, q.y, 20.0, q.h), Font::Small, DIM);
                } else {
                    c.text(&human(e.size), r(q.x + q.w - 112.0, q.y, 100.0, q.h), Font::Small, DIM, Align::Right);
                }
                p.hits.push((q, a));
            });
        }
        self.entries = list;
        let y = b.y + b.h - 40.0;
        let label = if self.busy { t("İptal", "Cancel") } else { t("İndirilenler'e kopyala", "Copy to Downloads") };
        let bw = if self.busy { 100.0 } else { 214.0 };
        let on = self.busy || (self.linked && inside && !self.picked.is_empty());
        let icon = if self.busy { '\u{E711}' } else { '\u{E896}' };
        self.button(c, r(b.x + b.w - bw, y, bw, 40.0), icon, label, Act::Copy, !self.busy, on);
        let s = match (self.status.as_str(), inside) {
            ("", false) => t("Bir klasöre çift tıklayın", "Double-click a folder"),
            ("", true) => t("Dosyaları dışarı veya buraya sürükleyin", "Drag files out, or drop them here"),
            (s, _) => s,
        };
        let w = b.w - bw - 20.0;
        c.text(s, r(b.x + 4.0, y, w, if self.busy { 26.0 } else { 40.0 }), Font::Small, DIM, Align::Left);
        if self.busy {
            c.fill(r(b.x + 4.0, y + 29.0, w, 5.0), 2.5, LINE);
            c.fill(r(b.x + 4.0, y + 29.0, (w * self.progress.clamp(0.0, 1.0)).max(5.0), 5.0), 2.5, ACCENT);
        }
    }

    fn paint(&mut self) {
        let mut q: RECT = unsafe { zeroed() };
        unsafe { GetClientRect(self.hwnd, &mut q) };
        let dpi = unsafe { GetDpiForWindow(self.hwnd) }.max(96) as f32;
        let mut c = match self.canvas.take() {
            Some(c) => c,
            None => match Canvas::new(self.hwnd as isize, q.right as u32, q.bottom as u32, dpi) {
                Ok(c) => c,
                Err(e) => return log(&tf!("çizim: {}", "drawing: {}", e.message())),
            },
        };
        let (w, h) = (q.right as f32 * 96.0 / dpi, q.bottom as f32 * 96.0 / dpi);
        self.hits.clear();
        unsafe { c.rt.BeginDraw() };
        c.fill(r(0.0, 0.0, w, h), 0.0, BG);
        self.sidebar(&c, h);
        c.alpha = self.enter;
        let b = r(SIDEBAR + 28.0, 22.0 + 10.0 * (1.0 - self.enter), w - SIDEBAR - 56.0, h - 44.0);
        match self.page {
            Page::Home => self.home(&c, b),
            Page::Windows => self.windows(&c, b),
            Page::Files => self.files(&c, b),
        }
        c.alpha = 1.0;
        // Ekran kartı sıfırlanırsa bir sonraki çizimde baştan kurulur.
        if unsafe { c.rt.EndDraw(None, None) }.is_ok() {
            self.canvas = Some(c);
        }
    }

    fn at(&self, l: LPARAM) -> (f32, f32) {
        let k = 96.0 / unsafe { GetDpiForWindow(self.hwnd) }.max(96) as f32;
        ((l & 0xffff) as i16 as f32 * k, (l >> 16 & 0xffff) as i16 as f32 * k)
    }
}

fn show(h: HWND, on: bool) {
    with(|p| {
        if on {
            p.windows = windows_list();
            p.enter = 0.0;
            p.wake();
        }
    });
    unsafe {
        if on {
            ShowWindow(h, if IsIconic(h) != 0 { SW_RESTORE } else { SW_SHOW });
            SetForegroundWindow(h);
            SetTimer(h, T_LIST, 1000, None);
        } else {
            KillTimer(h, T_LIST);
            ShowWindow(h, SW_HIDE);
        }
    }
}

fn down(k: u16) -> bool {
    unsafe { GetKeyState(k as i32) < 0 }
}

unsafe extern "system" fn panel_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_UI => {
            let q = with(|p| p.post.queue.clone());
            while let Some(m) = q.as_ref().and_then(|q| q.lock().unwrap().pop_front()) {
                with(|p| p.handle(m));
            }
            0
        }
        WM_TOGGLE => {
            show(h, IsWindowVisible(h) == 0 || IsIconic(h) != 0 || GetForegroundWindow() != h);
            0
        }
        WM_PAINT => {
            with(|p| p.paint());
            ValidateRect(h, null());
            0
        }
        WM_ERASEBKGND => 1,
        WM_TIMER => {
            with(|p| {
                if w == T_ANIM {
                    p.step()
                } else if p.page != Page::Files {
                    p.windows = windows_list();
                    InvalidateRect(h, null(), 0);
                }
            });
            0
        }
        WM_SIZE | WM_DPICHANGED => {
            if m == WM_DPICHANGED {
                let q = &*(l as *const RECT);
                let f = SWP_NOZORDER | SWP_NOACTIVATE;
                SetWindowPos(h, null_mut(), q.left, q.top, q.right - q.left, q.bottom - q.top, f);
            }
            with(|p| {
                p.canvas = None;
                InvalidateRect(h, null(), 0);
            });
            0
        }
        WM_GETMINMAXINFO => {
            let k = GetDpiForWindow(h).max(96) as i32;
            (*(l as *mut MINMAXINFO)).ptMinTrackSize = POINT { x: 780 * k / 96, y: 540 * k / 96 };
            0
        }
        WM_MOUSEMOVE => {
            let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
            TrackMouseEvent(&mut t);
            // Sürükleme bitene kadar sürer; bu sırada pencere başka işlere açık kalmalı.
            let job = with(|p| {
                let (x, y) = p.at(l);
                p.mouse = Some((x, y));
                p.wake();
                let (_, a, b) = p.press.filter(|q| (q.1 - x).hypot(q.2 - y) > 6.0)?;
                let _ = (a, b);
                p.press = None;
                p.path.as_ref().map(|_| (p.hub.clone(), p.selected()))
            })
            .flatten();
            if let Some((hub, paths)) = job.filter(|j| !j.1.is_empty()) {
                ReleaseCapture();
                drag::start(hub, paths);
            }
            0
        }
        WM_MOUSELEAVE => {
            with(|p| {
                p.mouse = None;
                p.wake();
            });
            0
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            SetFocus(h);
            with(|p| {
                p.mouse = Some(p.at(l));
                let (x, y) = p.at(l);
                match p.hovered() {
                    Some(Act::Row(i)) if m == WM_LBUTTONDBLCLK => p.open_row(i),
                    Some(Act::Row(i)) => {
                        let (c, s) = (down(VK_CONTROL), down(VK_SHIFT));
                        if c || s || !p.picked.contains(&i) {
                            p.pick(i, c, s);
                        }
                        p.press = Some((i, x, y));
                        SetCapture(h);
                    }
                    Some(a) => p.click(a),
                    None => p.picked.clear(),
                }
                p.wake();
            });
            0
        }
        WM_LBUTTONUP => {
            ReleaseCapture();
            with(|p| {
                if let Some((i, ..)) = p.press.take() {
                    if !down(VK_CONTROL) && !down(VK_SHIFT) {
                        p.picked.clear();
                        p.pick(i, false, false);
                    }
                }
                p.wake();
            });
            0
        }
        WM_MOUSEWHEEL => {
            with(|p| p.scroll_by(-((w >> 16) as i16 as f32) * ROW * 2.0 / 120.0));
            0
        }
        WM_KEYDOWN => {
            with(|p| {
                match w as u16 {
                    VK_BACK if p.page == Page::Files => p.up(),
                    VK_RETURN if p.page == Page::Files => p.open_row(p.anchor),
                    VK_UP => p.arrow(-1),
                    VK_DOWN => p.arrow(1),
                    VK_A if down(VK_CONTROL) => p.picked = (0..p.entries.len()).collect(),
                    _ => {}
                }
                p.wake();
            });
            0
        }
        WM_CLOSE => {
            show(h, false);
            0
        }
        _ => DefWindowProcW(h, m, w, l),
    }
}

/// Tepsideki simgeden pencereyi açıp kapatmak için.
#[derive(Clone)]
pub struct Handle(Post);

impl Handle {
    pub fn toggle(&self) {
        let h = self.0.hwnd.load(Ordering::SeqCst);
        unsafe {
            // Öne gelme hakkı şu an simgeye tıklanan parçacıkta.
            AllowSetForegroundWindow(windows_sys::Win32::System::Threading::GetCurrentProcessId());
            PostMessageW(h as HWND, WM_TOGGLE, 0, 0)
        };
    }
    pub fn link(&self, up: bool) {
        self.0.send(Ui::Link(up));
    }
    pub fn new() -> Handle {
        Handle(Post::default())
    }
}

unsafe fn build(hub: Arc<Hub>, video: Arc<Video>, post: Post, side: Side, first: bool) -> Res<()> {
    let inst = GetModuleHandleW(null());
    let class = wide("YanyanaPanel");
    let mut c: WNDCLASSW = zeroed();
    c.style = CS_DBLCLKS;
    c.lpfnWndProc = Some(panel_proc);
    c.hInstance = inst;
    c.lpszClassName = class.as_ptr();
    c.hIcon = make_icon(32, true);
    c.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
    RegisterClassW(&c);
    let title = wide("Yanyana");
    let hwnd = CreateWindowExW(
        0, class.as_ptr(), title.as_ptr(), WS_OVERLAPPEDWINDOW,
        CW_USEDEFAULT, CW_USEDEFAULT, 900, 600, null_mut(), null_mut(), inst, null(),
    );
    if hwnd.is_null() {
        return Err(t("pencere açılamadı", "could not open the window").into());
    }
    // Koyu başlık çubuğu (20) ve pencereyle aynı renk (35).
    for (id, v) in [(20u32, 1u32), (35, gdi(SIDE))] {
        DwmSetWindowAttribute(hwnd, id, &v as *const u32 as *const _, 4);
    }
    let dpi = GetDpiForWindow(hwnd).max(96);
    let mut q = RECT { left: 0, top: 0, right: 900 * dpi as i32 / 96, bottom: 580 * dpi as i32 / 96 };
    AdjustWindowRectExForDpi(&mut q, WS_OVERLAPPEDWINDOW, 0, 0, dpi);
    let mut area: RECT = zeroed();
    SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut area as *mut _ as *mut _, 0);
    let (w, h) = (q.right - q.left, q.bottom - q.top);
    let (x, y) = ((area.left + area.right - w) / 2, (area.top + area.bottom - h) / 2);
    SetWindowPos(hwnd, null_mut(), x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    let p = Panel {
        hub, video, side, hwnd,
        post: post.clone(),
        canvas: None,
        page: Page::Home,
        hits: vec![],
        mouse: None,
        hot: vec![],
        enter: 1.0,
        scroll: 0.0,
        scroll_to: 0.0,
        max_scroll: 0.0,
        picked: BTreeSet::new(),
        anchor: 0,
        press: None,
        windows: vec![],
        path: None,
        roots: vec![],
        entries: vec![],
        token: 0,
        busy: false,
        progress: 0.0,
        linked: false,
        status: String::new(),
    };
    PANEL.with(|x| *x.borrow_mut() = Some(p));
    let can_drop = || with(|p| p.page == Page::Files && p.linked && p.path.is_some() && !p.busy).unwrap_or(false);
    drag::accept(hwnd as _, Box::new(can_drop), Box::new(|f| { with(|p| p.dropped(f)); }))?;
    post.hwnd.store(hwnd as isize, Ordering::SeqCst);
    PostMessageW(hwnd, WM_UI, 0, 0);
    if first {
        PostMessageW(hwnd, WM_TOGGLE, 0, 0);
    }
    Ok(())
}

pub fn run(hub: Arc<Hub>, video: Arc<Video>, handle: Handle, side: Side, first: bool) {
    std::thread::spawn(move || unsafe {
        drag::init();
        if let Err(e) = build(hub, video, handle.0, side, first) {
            log(&tf!("pencere: {e}", "window: {e}"));
            return;
        }
        let mut m: MSG = zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::human;

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(human(512), "512 B");
        assert_eq!(human(1536), "1,5 KB");
        assert_eq!(human(3 << 30), "3,0 GB");
    }
}