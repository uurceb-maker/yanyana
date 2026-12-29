//! Öbür PC'nin penceresini bu ekranda gösteren vekil pencere. Kendi başlığı yoktur:
//! görüntüdeki gerçek başlık çubuğundan tutulup taşınır.

use crate::lang::t;
use crate::anim::{self, Cmd};
use crate::gpu::{init_thread, Decoder, Gpu, Screen};
use crate::log;
use crate::look::{gdi, make_icon, ACCENT, DEEP, SOFT};
use crate::video::{bounds, frac, Line, ACK, INPUT, IN_AT, IN_BUTTON, IN_FOCUS, IN_KEY, IN_MAX, IN_OVER, IN_SIZE, IN_WHEEL};
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const CLASS: &str = "YanyanaVekil";
const WM_BYE: u32 = WM_APP + 1;
/// İlk kare çizildi, pencere görünebilir.
const WM_FIRST: u32 = WM_APP + 2;
const WM_DROP: u32 = WM_APP + 3;
/// Görüntünün boyutu değişti.
const WM_FIT: u32 = WM_APP + 4;
pub const WM_HIT: u32 = WM_APP + 5;
pub const WM_SHAPE: u32 = WM_APP + 6;
pub const WM_DELAY: u32 = WM_APP + 7;
/// Animasyon bitti, gerçek pencere görünür oldu.
const WM_SHOWN: u32 = WM_APP + 8;
/// Kaynak pencerenin durumu değişti (bayraklar: `Limits`).
const WM_LIMITS: u32 = WM_APP + 9;
const T_FOLLOW: usize = 1;
const T_LABEL: usize = 2;
const T_FIT: usize = 3;

const SHAPES: [*const u16; 9] = [
    IDC_ARROW, IDC_IBEAM, IDC_HAND, IDC_SIZEWE, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZENESW, IDC_SIZEALL, IDC_WAIT,
];

const CAN_SIZE: u32 = 1;
const ZOOMED: u32 = 2;
/// Boyutlandırmak için tutulan kenarın ve köşenin kalınlığı (%100 ölçekte piksel).
const BAND: i32 = 6;
const CORNER: i32 = 16;

/// Bir vekil pencere şu an kenarından boyutlandırılıyor: öbür ekrana geçiş sayılmasın.
pub static SIZING: AtomicBool = AtomicBool::new(false);

/// Kaynak pencerenin izin verdiği boyutlar (kendi pikselleriyle).
#[derive(Default)]
struct Limits {
    min: AtomicU64,
    max: AtomicU64,
}

/// Pencere yaşar ve çizilir ama ekranda görünmez.
pub fn cloak(h: isize, on: bool) {
    unsafe {
        dwm(h as HWND, 13, on as u32);
        if !on {
            PostMessageW(h as HWND, WM_SHOWN, 0, 0);
        }
    }
}

/// Bu PC'deki imlecin biçimi (`SHAPES` sırası).
pub fn cursor_shape() -> u32 {
    unsafe {
        let mut c: CURSORINFO = zeroed();
        c.cbSize = size_of::<CURSORINFO>() as u32;
        GetCursorInfo(&mut c);
        SHAPES.iter().position(|s| LoadCursorW(null_mut(), *s) == c.hCursor).unwrap_or(0) as u32
    }
}

pub struct View {
    pub id: u32,
    pub size: (u32, u32),
    /// Sıkıştırılmış alan; pencere bunun sol üstündedir.
    pub canvas: (u32, u32),
    pub key: bool,
    pub data: Vec<u8>,
    pub got: Instant,
}

struct State {
    line: Line,
    /// Pencerenin ve görüntünün boyutu (genişlik << 32 | yükseklik).
    size: AtomicU64,
    video: AtomicU64,
    /// Farenin tuttuğu yer; yoksa pencere ortada açılır.
    grab: Option<(f32, f32)>,
    follow: AtomicBool,
    over: AtomicBool,
    btns: AtomicU8,
    shape: AtomicU32,
    label: AtomicIsize,
    greeted: AtomicBool,
    /// Kenarından tutulup boyutlandırılıyor; görüntünün boyutu buna uyacak.
    sizing: AtomicBool,
    /// Kaynaktan istenen son boyut, istendiği an ve tutulan kenar.
    want: AtomicU64,
    asked: AtomicU64,
    edge: AtomicU32,
    limits: Arc<Limits>,
    flags: AtomicU32,
    /// Görüntünün şu anki ölçeği ve en büyük ölçeği (f32 bitleri). Büyük bir pencere küçük
    /// ekrana sığsın diye küçültülmüşse boyutlandırırken de o ölçekte kalır.
    zoom: AtomicU32,
    base: AtomicU32,
    /// Büyütülmeden önceki yeri; `back`: eski yerine dönecek.
    home: AtomicU64,
    back: AtomicBool,
    /// Aynı anda açık pencereler üst üste binmesin.
    nth: i32,
    /// Başlığa son basılan an (çift tıklama için).
    caption: AtomicU64,
    /// Kapanış animasyonu sürüyor; görüntü o bitene kadar bellekte kalmalı.
    leaving: Arc<AtomicBool>,
}

fn get(a: &AtomicU32) -> f32 {
    f32::from_bits(a.load(Ordering::Relaxed))
}
fn set(a: &AtomicU32, v: f32) {
    a.store(v.to_bits(), Ordering::Relaxed);
}

/// Pencerenin içindeki noktada hangi kenar var (HTLEFT...); yoksa 0.
fn edge_at(x: i32, y: i32, w: i32, h: i32, band: i32, corner: i32) -> u32 {
    if x < 0 || y < 0 || x >= w || y >= h || !(x < band || y < band || x >= w - band || y >= h - band) {
        return 0;
    }
    let (l, r, t, b) = (x < corner, x >= w - corner, y < corner, y >= h - corner);
    match () {
        _ if t && l => HTTOPLEFT,
        _ if t && r => HTTOPRIGHT,
        _ if b && l => HTBOTTOMLEFT,
        _ if b && r => HTBOTTOMRIGHT,
        _ if x < band => HTLEFT,
        _ if x >= w - band => HTRIGHT,
        _ if y < band => HTTOP,
        _ => HTBOTTOM,
    }
}

fn pack(a: u32, b: u32) -> u64 {
    (a as u64) << 32 | b as u64
}

impl State {
    fn input(&self, kind: u8, parts: &[&[u8]]) {
        let mut m = vec![kind];
        parts.iter().for_each(|p| m.extend(*p));
        self.line.send(INPUT, &[&m]);
    }

    /// İmlecin görüntüdeki yeri.
    fn at(&self, l: LPARAM) -> [u8; 4] {
        let s = self.size.load(Ordering::Relaxed);
        let (w, h) = (((s >> 32) as f32).max(1.0), (s as u32 as f32).max(1.0));
        let (x, y) = ((l & 0xffff) as i16 as f32 + 0.5, (l >> 16 & 0xffff) as i16 as f32 + 0.5);
        let (a, b) = (frac(x / w), frac(y / h));
        [a[0], a[1], b[0], b[1]]
    }

    fn set_over(&self, on: bool) {
        if self.over.swap(on, Ordering::Relaxed) != on {
            self.input(IN_OVER, &[&[on as u8]]);
        }
    }

    /// Görüntünün ekrana sığan boyutu ve imlecin bulunduğu ekranın çalışma alanı.
    fn fit(&self) -> (i32, i32, RECT, POINT) {
        let v = self.video.load(Ordering::Relaxed);
        let (w, h) = ((v >> 32) as f32, v as u32 as f32);
        let mut p = POINT { x: 0, y: 0 };
        let mut m: MONITORINFO = unsafe { zeroed() };
        m.cbSize = size_of::<MONITORINFO>() as u32;
        unsafe {
            GetCursorPos(&mut p);
            GetMonitorInfoW(MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST), &mut m);
        }
        let a = m.rcWork;
        let k = ((a.right - a.left) as f32 / w).min((a.bottom - a.top) as f32 / h).min(get(&self.base));
        set(&self.zoom, k);
        ((w * k).round() as i32, (h * k).round() as i32, a, p)
    }

    /// Kenardan boyutlandırmayı Windows'un kendi döngüsü yürütür; bitince döner.
    unsafe fn size_by(&self, h: HWND, edge: usize, at: LPARAM) {
        let k = get(&self.zoom);
        let k = if k < 0.9 { k } else { 1.0 };
        set(&self.zoom, k);
        set(&self.base, k);
        self.edge.store(edge as u32, Ordering::Relaxed);
        self.sizing.store(true, Ordering::Relaxed);
        SIZING.store(true, Ordering::Relaxed);
        DefWindowProcW(h, WM_NCLBUTTONDOWN, edge, at);
        SIZING.store(false, Ordering::Relaxed);
        self.sizing.store(false, Ordering::Relaxed);
        SetTimer(h, T_FIT, 60, None); // programın kabul ettiği son boyuta otur
    }

    fn place(&self, hwnd: HWND, last: bool) {
        let (w, h, a, p) = self.fit();
        let (x, y) = match self.grab {
            Some((gx, gy)) => {
                let (x, y) = (p.x - (gx * w as f32) as i32, p.y - (gy * h as f32) as i32);
                if last {
                    inside(x, y, w, h, a)
                } else {
                    (x, y)
                }
            }
            None => {
                let d = self.nth * 40;
                inside((a.left + a.right - w) / 2 + d, (a.top + a.bottom - h) / 2 + d, w, h, a)
            }
        };
        unsafe { SetWindowPos(hwnd, null_mut(), x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE) };
    }
}

/// Bırakılan pencere ekranın dışında kalmasın.
pub fn inside(x: i32, y: i32, w: i32, h: i32, a: RECT) -> (i32, i32) {
    (x.min(a.right - w).max(a.left), y.min(a.bottom - h).max(a.top))
}

/// Bırakılınca pencere kapanır.
pub struct Viewer {
    pub title: String,
    tx: Sender<View>,
    hwnd: Arc<AtomicIsize>,
    leaving: Arc<AtomicBool>,
    limits: Arc<Limits>,
}

impl Viewer {
    /// `nth`: o an açık olan başka pencere sayısı.
    pub fn open(line: Line, size: (u32, u32), title: String, grab: Option<(f32, f32)>, nth: usize) -> Viewer {
        let (tx, rx) = channel();
        let (ready, wait) = channel();
        let hwnd = Arc::new(AtomicIsize::new(0));
        let leaving = Arc::new(AtomicBool::new(false));
        let limits = Arc::new(Limits::default());
        let (h, gone, lim) = (hwnd.clone(), leaving.clone(), limits.clone());
        let name = title.clone();
        thread::spawn(move || unsafe {
            let state = Arc::new(State {
                line,
                size: AtomicU64::new(0),
                video: AtomicU64::new(pack(size.0.max(2), size.1.max(2))),
                grab,
                follow: AtomicBool::new(grab.is_some()),
                over: AtomicBool::new(false),
                btns: AtomicU8::new(0),
                shape: AtomicU32::new(0),
                label: AtomicIsize::new(0),
                greeted: AtomicBool::new(false),
                sizing: AtomicBool::new(false),
                want: AtomicU64::new(0),
                asked: AtomicU64::new(0),
                edge: AtomicU32::new(0),
                limits: lim,
                flags: AtomicU32::new(0),
                zoom: AtomicU32::new(1f32.to_bits()),
                base: AtomicU32::new(1f32.to_bits()),
                home: AtomicU64::new(0),
                back: AtomicBool::new(false),
                nth: nth as i32,
                caption: AtomicU64::new(0),
                leaving: gone,
            });
            let w = create(&name, &state);
            h.store(w as isize, Ordering::SeqCst);
            let _ = ready.send(());
            if w.is_null() {
                return log(t("görüntü penceresi açılamadı", "could not open the picture window"));
            }
            let (s, id) = (state.clone(), w as isize);
            // Kareler ayrı parçacıkta açılır; pencere taşınırken de görüntü akar.
            let work = thread::spawn(move || {
                init_thread();
                if let Err(e) = draw(id, &s, &rx) {
                    log(&tf!("görüntü açılamadı: {}", "could not decode the picture: {}", e.message()));
                }
                PostMessageW(id as HWND, WM_BYE, 0, 0);
            });
            let mut m: MSG = zeroed();
            while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
                DispatchMessageW(&m);
            }
            let _ = work.join();
        });
        let _ = wait.recv();
        Viewer { title, tx, hwnd, leaving, limits }
    }

    /// Pencere artık gidiyor. İlk kez çağrıldıysa `true`.
    pub fn leave(&self) -> bool {
        !self.leaving.swap(true, Ordering::SeqCst)
    }

    pub fn hwnd(&self) -> isize {
        self.hwnd.load(Ordering::SeqCst)
    }

    pub fn limits(&self, flags: u32, min: (u32, u32), max: (u32, u32)) {
        self.limits.min.store(pack(min.0, min.1), Ordering::Relaxed);
        self.limits.max.store(pack(max.0, max.1), Ordering::Relaxed);
        self.tell(WM_LIMITS, flags);
    }

    pub fn frame(&self, v: View) {
        let _ = self.tx.send(v);
    }

    pub fn tell(&self, m: u32, v: u32) {
        unsafe { PostMessageW(self.hwnd() as HWND, m, v as WPARAM, 0) };
    }

    pub fn drop_here(&self) {
        self.tell(WM_DROP, 0);
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        // Kanal kapanınca çizen parçacık biter ve pencereyi kapatır.
        let hwnd = self.hwnd();
        let seen = unsafe { IsWindowVisible(hwnd as HWND) != 0 && IsIconic(hwnd as HWND) == 0 };
        if seen && self.leave() {
            anim::send(Cmd::Leave { hwnd, grab: (0.5, 0.5), from: bounds(hwnd) });
        }
    }
}

fn draw(hwnd: isize, s: &State, rx: &Receiver<View>) -> windows::core::Result<()> {
    let g = Gpu::new()?;
    // İlk kare beklemesin diye çözücü ve ekran şimdiden açılır.
    let v = s.video.load(Ordering::Relaxed);
    let guess = (((v >> 32) as u32).max(256), (v as u32).max(256));
    let mut dec: Option<(Decoder, (u32, u32))> = Some((Decoder::new(&g, guess)?, guess));
    let mut screen: Option<Screen> = None;
    let mut first = true;
    let win = || {
        let w = s.size.load(Ordering::Relaxed);
        ((w >> 32) as u32, w as u32)
    };
    loop {
        // Yeni kare gelmese de pencerenin yeni boyutunda çizilir.
        let wait = if s.sizing.load(Ordering::Relaxed) { 8 } else { 40 };
        let View { id, size, canvas, key, data, got } = match rx.recv_timeout(Duration::from_millis(wait)) {
            Ok(v) => v,
            Err(RecvTimeoutError::Timeout) => {
                if let Some(x) = screen.as_mut().filter(|x| win().0 > 0 && win().1 > 0 && x.size != win()) {
                    x.draw(&g, win(), get(&s.zoom))?;
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if dec.as_ref().is_none_or(|d| d.1 != canvas) {
            dec = None;
            if key {
                dec = Some((Decoder::new(&g, canvas)?, canvas));
            }
        }
        if s.video.swap(pack(size.0, size.1), Ordering::Relaxed) != pack(size.0, size.1) {
            unsafe { PostMessageW(hwnd as HWND, WM_FIT, 0, 0) };
        }
        let mut drawn = 0;
        if let Some((d, _)) = &mut dec {
            let win = win();
            if win.0 > 0 && win.1 > 0 {
                if screen.is_none() {
                    screen = Some(Screen::new(&g, hwnd, win)?);
                }
                let scr = screen.as_mut().unwrap();
                drawn = d.decode(&data, |tex, slice| scr.show(&g, tex, slice, size, win, get(&s.zoom)))?;
            } else {
                d.decode(&data, |_, _| Ok(()))?; // simge durumunda: çizme ama sırayı bozma
            }
        }
        if drawn > 0 && std::mem::take(&mut first) {
            unsafe { PostMessageW(hwnd as HWND, WM_FIRST, 0, 0) };
        }
        let us = got.elapsed().as_micros() as u32;
        if !s.line.send(ACK, &[&id.to_le_bytes(), &us.to_le_bytes()]) {
            break;
        }
    }
    if s.leaving.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(700));
    }
    Ok(())
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

unsafe fn dwm(h: HWND, id: u32, v: u32) {
    DwmSetWindowAttribute(h, id, &v as *const u32 as *const _, 4);
}

unsafe fn create(title: &str, state: &Arc<State>) -> HWND {
    let inst = GetModuleHandleW(null());
    let (class, tag) = (wide(CLASS), wide("YanyanaEtiket"));
    let mut c: WNDCLASSW = zeroed();
    c.lpfnWndProc = Some(view_proc);
    c.hInstance = inst;
    c.lpszClassName = class.as_ptr();
    c.hbrBackground = GetStockObject(BLACK_BRUSH);
    c.hIcon = make_icon(32, true);
    RegisterClassW(&c);
    c.lpfnWndProc = Some(label_proc);
    c.lpszClassName = tag.as_ptr();
    RegisterClassW(&c);
    let p = Arc::into_raw(state.clone());
    // Büyütme düğmesi yok: ekran kenarına yapışıp görüntünün oranını bozmasın.
    let style = WS_POPUP | WS_THICKFRAME | WS_SYSMENU | WS_MINIMIZEBOX;
    let hwnd = CreateWindowExW(
        WS_EX_APPWINDOW, class.as_ptr(), wide(title).as_ptr(), style,
        0, 0, 640, 480, null_mut(), null_mut(), inst, p as *const _,
    );
    if hwnd.is_null() {
        return hwnd;
    }
    dwm(hwnd, 13, 1); // animasyonla görünene kadar gizli
    dwm(hwnd, 33, 2); // yuvarlak köşe
    dwm(hwnd, 34, gdi(ACCENT)); // öbür PC'den geldiği belli olsun diye yeşil çerçeve
    let ex = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
    let label = CreateWindowExW(
        ex, tag.as_ptr(), wide(t("Öbür PC'den canlı", "Live from the other PC")).as_ptr(), WS_POPUP, 0, 0, 10, 10, hwnd, null_mut(), inst, null(),
    );
    SetLayeredWindowAttributes(label, 0, 240, LWA_ALPHA);
    dwm(label, 33, 2);
    state.label.store(label as isize, Ordering::Relaxed);
    state.place(hwnd, false);
    if state.grab.is_some() {
        SetTimer(hwnd, T_FOLLOW, 10, None);
    }
    hwnd
}

/// Pencerenin sol altında birkaç saniye görünen küçük etiket.
unsafe extern "system" fn label_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m != WM_PAINT {
        return DefWindowProcW(h, m, w, l);
    }
    let mut ps: PAINTSTRUCT = zeroed();
    let dc = BeginPaint(h, &mut ps);
    let mut r: RECT = zeroed();
    GetClientRect(h, &mut r);
    let k = r.bottom;
    let back = CreateSolidBrush(gdi(DEEP));
    FillRect(dc, &r, back);
    let dot = CreateSolidBrush(gdi(ACCENT));
    let old = SelectObject(dc, dot);
    SelectObject(dc, GetStockObject(NULL_PEN));
    Ellipse(dc, k * 4 / 10, k * 38 / 100, k * 7 / 10, k * 68 / 100);
    let font = CreateFontW(-k * 42 / 100, 0, 0, 0, 500, 0, 0, 0, 1, 0, 0, 5, 0, wide("Segoe UI").as_ptr());
    let old_font = SelectObject(dc, font);
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(dc, gdi(SOFT));
    let mut t = [0u16; 80];
    let n = GetWindowTextW(h, t.as_mut_ptr(), 80);
    r.left = k * 9 / 10;
    DrawTextW(dc, t.as_ptr(), n, &mut r, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    SelectObject(dc, old);
    SelectObject(dc, old_font);
    for o in [back, dot, font] {
        DeleteObject(o);
    }
    EndPaint(h, &ps);
    0
}

unsafe fn put_label(h: HWND, s: &State) {
    let mut r: RECT = zeroed();
    GetWindowRect(h, &mut r);
    let k = GetDpiForWindow(h).max(96) as i32;
    let (w, t, g) = (212 * k / 96, 30 * k / 96, 14 * k / 96);
    let f = SWP_NOZORDER | SWP_NOACTIVATE;
    SetWindowPos(s.label.load(Ordering::Relaxed) as HWND, null_mut(), r.left + g, r.bottom - t - g, w, t, f);
}

unsafe extern "system" fn view_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m == WM_NCCREATE {
        SetWindowLongPtrW(h, GWLP_USERDATA, (*(l as *const CREATESTRUCTW)).lpCreateParams as isize);
    }
    let p = GetWindowLongPtrW(h, GWLP_USERDATA) as *const State;
    if p.is_null() {
        return DefWindowProcW(h, m, w, l);
    }
    let s = &*p;
    let label = s.label.load(Ordering::Relaxed) as HWND;
    let button = |btn: u8, down: bool| {
        let bit = 1u8 << btn;
        let before = if down { s.btns.fetch_or(bit, Ordering::Relaxed) } else { s.btns.fetch_and(!bit, Ordering::Relaxed) };
        if down {
            SetForegroundWindow(h);
            SetCapture(h);
        } else {
            if before & bit == 0 {
                return; // buraya basılmamıştı (taşınırken gelen bırakma)
            }
            if before & !bit == 0 {
                ReleaseCapture();
            }
        }
        s.set_over(true);
        s.input(IN_BUTTON, &[&[btn, down as u8], &s.at(l)]);
    };
    let x = if (w >> 16) as u16 == 2 { 4 } else { 3 };
    match m {
        WM_NCCALCSIZE if w != 0 => return 0, // tamamı görüntü
        WM_NCHITTEST => {
            let ok = s.flags.load(Ordering::Relaxed) & (CAN_SIZE | ZOOMED) == CAN_SIZE;
            if ok && !s.follow.load(Ordering::Relaxed) && s.btns.load(Ordering::Relaxed) == 0 {
                let (mut r, k): (RECT, i32) = (zeroed(), GetDpiForWindow(h).max(96) as i32);
                GetWindowRect(h, &mut r);
                let (x, y) = ((l & 0xffff) as i16 as i32 - r.left, (l >> 16 & 0xffff) as i16 as i32 - r.top);
                let e = edge_at(x, y, r.right - r.left, r.bottom - r.top, BAND * k / 96, CORNER * k / 96);
                if e != 0 {
                    return e as LRESULT;
                }
            }
            return HTCLIENT as LRESULT;
        }
        WM_NCLBUTTONDOWN if (HTLEFT as usize..=HTBOTTOMRIGHT as usize).contains(&w) => {
            SetForegroundWindow(h);
            s.size_by(h, w, l);
            return 0;
        }
        WM_NCLBUTTONDBLCLK => return 0,
        WM_GETMINMAXINFO if s.sizing.load(Ordering::Relaxed) => {
            let (min, max, k) = (s.limits.min.load(Ordering::Relaxed), s.limits.max.load(Ordering::Relaxed), get(&s.zoom));
            let to = |v: u64| POINT { x: ((v >> 32) as f32 * k).round() as i32, y: (v as u32 as f32 * k).round() as i32 };
            if min != 0 && max != 0 {
                let i = &mut *(l as *mut MINMAXINFO);
                (i.ptMinTrackSize, i.ptMaxTrackSize) = (to(min), to(max));
            }
            return 0;
        }
        WM_LIMITS => {
            let old = s.flags.swap(w as u32, Ordering::Relaxed);
            if old & ZOOMED != 0 && w as u32 & ZOOMED == 0 && s.home.load(Ordering::Relaxed) != 0 {
                s.back.store(true, Ordering::Relaxed);
            }
            return 0;
        }
        WM_NCACTIVATE => return DefWindowProcW(h, m, w, -1),
        WM_ERASEBKGND => return 1,
        WM_SIZE => {
            let (a, b) = ((l & 0xffff) as u32, (l >> 16 & 0xffff) as u32);
            s.size.store(if w as u32 == SIZE_MINIMIZED { 0 } else { pack(a, b) }, Ordering::Relaxed);
            if s.sizing.load(Ordering::Relaxed) && a > 0 && b > 0 {
                let k = get(&s.zoom);
                let (a, b) = ((a as f32 / k).round() as u32, (b as f32 / k).round() as u32);
                s.want.store(pack(a & !1, b & !1), Ordering::Relaxed);
                s.asked.store(GetTickCount64(), Ordering::Relaxed);
                s.input(IN_SIZE, &[&(a as u16).to_le_bytes(), &(b as u16).to_le_bytes()]);
            }
            return 0;
        }
        WM_WINDOWPOSCHANGED => put_label(h, s),
        WM_TIMER if w == T_FOLLOW => {
            if s.follow.load(Ordering::Relaxed) {
                s.place(h, false);
            }
            return 0;
        }
        WM_TIMER if w == T_LABEL => {
            KillTimer(h, T_LABEL);
            ShowWindow(label, SW_HIDE);
            return 0;
        }
        WM_FIRST => {
            ShowWindow(h, SW_SHOWNA);
            SetWindowPos(h, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            SetForegroundWindow(h);
            let grab = s.grab.filter(|_| s.follow.load(Ordering::Relaxed));
            anim::send(Cmd::Arrive { hwnd: h as isize, grab });
            return 0;
        }
        WM_SHOWN => {
            if !s.greeted.swap(true, Ordering::Relaxed) {
                put_label(h, s);
                ShowWindow(label, SW_SHOWNA);
                SetTimer(h, T_LABEL, 3500, None);
            }
            return 0;
        }
        WM_DROP => {
            if s.follow.swap(false, Ordering::Relaxed) {
                KillTimer(h, T_FOLLOW);
                s.place(h, true);
                let mut to: RECT = zeroed();
                GetWindowRect(h, &mut to);
                anim::send(Cmd::Land { hwnd: h as isize, to });
            }
            return 0;
        }
        WM_TIMER if w == T_FIT => {
            KillTimer(h, T_FIT);
            PostMessageW(h, WM_FIT, 0, 0);
            return 0;
        }
        WM_FIT => {
            if !s.sizing.load(Ordering::Relaxed) && IsIconic(h) == 0 {
                // İstenen boyuttaki görüntü yolda: eski boyuta dönüp sıçrama, onu bekle.
                let want = s.want.load(Ordering::Relaxed);
                let late = GetTickCount64() - s.asked.load(Ordering::Relaxed) > 700;
                if want != 0 && want != s.video.load(Ordering::Relaxed) && !late {
                    SetTimer(h, T_FIT, 60, None);
                    return 0;
                }
                s.want.store(0, Ordering::Relaxed);
                let edge = s.edge.swap(0, Ordering::Relaxed);
                let (a, b, area, _) = s.fit();
                let mut r: RECT = zeroed();
                GetWindowRect(h, &mut r);
                let bigger = a > r.right - r.left || b > r.bottom - r.top;
                let (x, y) = if s.flags.load(Ordering::Relaxed) & ZOOMED != 0 {
                    ((area.left + area.right - a) / 2, area.top)
                } else if s.back.swap(false, Ordering::Relaxed) {
                    let p = s.home.swap(0, Ordering::Relaxed);
                    inside((p >> 32) as i32, p as u32 as i32, a, b, area)
                } else if edge != 0 {
                    // Tutulmayan kenar yerinde kalır.
                    let left = matches!(edge, HTLEFT | HTTOPLEFT | HTBOTTOMLEFT);
                    let top = matches!(edge, HTTOP | HTTOPLEFT | HTTOPRIGHT);
                    (if left { r.right - a } else { r.left }, if top { r.bottom - b } else { r.top })
                } else if bigger {
                    inside(r.left, r.top, a, b, area) // ekrandan taşmasın
                } else {
                    (r.left, r.top)
                };
                SetWindowPos(h, null_mut(), x, y, a, b, SWP_NOZORDER | SWP_NOACTIVATE);
            }
            return 0;
        }
        WM_DELAY => {
            if w > 0 {
                SetWindowTextW(label, wide(&tf!("Öbür PC'den canlı, {w} ms", "Live from the other PC, {w} ms")).as_ptr());
                InvalidateRect(label, null(), 0);
            }
            return 0;
        }
        WM_SHAPE => {
            s.shape.store((w as u32).min(SHAPES.len() as u32 - 1), Ordering::Relaxed);
            SetCursor(LoadCursorW(null_mut(), SHAPES[s.shape.load(Ordering::Relaxed) as usize]));
            return 0;
        }
        WM_HIT => {
            let edge = (HTLEFT as usize..=HTBOTTOMRIGHT as usize).contains(&w);
            let now = GetTickCount64();
            let mut twice = false;
            if w == HTCAPTION as usize {
                twice = now - s.caption.load(Ordering::Relaxed) < GetDoubleClickTime() as u64;
                s.caption.store(if twice { 0 } else { now }, Ordering::Relaxed);
            }
            // Düğme hâlâ basılıysa Windows'un kendi taşıması ve boyutlandırması kullanılır.
            let held = s.btns.fetch_and(!1, Ordering::Relaxed) & 1 != 0;
            if twice {
                ReleaseCapture();
                if s.flags.load(Ordering::Relaxed) & ZOOMED == 0 {
                    let mut r: RECT = zeroed();
                    GetWindowRect(h, &mut r);
                    s.home.store(pack(r.left as u32, r.top as u32), Ordering::Relaxed);
                }
                set(&s.base, 1.0);
                s.input(IN_MAX, &[]);
            } else if held && (w == HTCAPTION as usize || edge) {
                ReleaseCapture();
                let mut q = POINT { x: 0, y: 0 };
                GetCursorPos(&mut q);
                let at = (q.y as isize & 0xffff) << 16 | (q.x as isize & 0xffff);
                if edge {
                    s.size_by(h, w, at);
                } else {
                    DefWindowProcW(h, WM_NCLBUTTONDOWN, w, at);
                }
            } else {
                ReleaseCapture();
                if w == HTMINBUTTON as usize {
                    ShowWindow(h, SW_MINIMIZE);
                }
            }
            return 0;
        }
        WM_SETCURSOR if (l & 0xffff) as u32 == HTCLIENT => {
            SetCursor(LoadCursorW(null_mut(), SHAPES[s.shape.load(Ordering::Relaxed) as usize]));
            return 1;
        }
        WM_MOUSEMOVE => {
            let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
            TrackMouseEvent(&mut t);
            if !s.follow.load(Ordering::Relaxed) {
                s.set_over(true);
                s.input(IN_AT, &[&s.at(l)]);
            }
            return 0;
        }
        WM_MOUSELEAVE => {
            if s.btns.load(Ordering::Relaxed) == 0 {
                s.set_over(false);
            }
            return 0;
        }
        WM_LBUTTONDOWN => return { button(0, true); 0 },
        WM_LBUTTONUP => return { button(0, false); 0 },
        WM_RBUTTONDOWN => return { button(1, true); 0 },
        WM_RBUTTONUP => return { button(1, false); 0 },
        WM_MBUTTONDOWN => return { button(2, true); 0 },
        WM_MBUTTONUP => return { button(2, false); 0 },
        WM_XBUTTONDOWN => return { button(x, true); 1 },
        WM_XBUTTONUP => return { button(x, false); 1 },
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let d = ((w >> 16) as u16).to_le_bytes();
            s.input(IN_WHEEL, &[&d, &[(m == WM_MOUSEHWHEEL) as u8]]);
            return 0;
        }
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            let (scan, ext) = ((l >> 16 & 0xff) as u16, l >> 24 & 1 != 0);
            let down = m == WM_KEYDOWN || m == WM_SYSKEYDOWN;
            s.input(IN_KEY, &[&(w as u16).to_le_bytes(), &scan.to_le_bytes(), &[ext as u8, down as u8]]);
            return 0;
        }
        WM_SETFOCUS | WM_KILLFOCUS => s.input(IN_FOCUS, &[&[(m == WM_SETFOCUS) as u8]]),
        WM_CLOSE => {
            s.line.send(5, &[&[0; 5]]); // RETURN: pencere kendi PC'sine döner
            return 0;
        }
        WM_BYE => {
            DestroyWindow(h);
            return 0;
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(h, GWLP_USERDATA, 0);
            drop(Arc::from_raw(p));
            PostQuitMessage(0);
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(h, m, w, l)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edges_are_easy_to_grab() {
        let e = |x, y| edge_at(x, y, 800, 600, 6, 16);
        assert_eq!((e(5, 300), e(794, 300), e(400, 5), e(400, 594)), (HTLEFT, HTRIGHT, HTTOP, HTBOTTOM));
        assert_eq!((e(2, 12), e(790, 2), e(3, 590), e(799, 599)), (HTTOPLEFT, HTTOPRIGHT, HTBOTTOMLEFT, HTBOTTOMRIGHT));
        assert_eq!((e(12, 12), e(400, 300), e(-1, 5), e(800, 5)), (0, 0, 0, 0));
    }

    #[test]
    fn dropped_window_stays_on_screen() {
        let a = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        assert_eq!(inside(-300, 50, 800, 600, a), (0, 50));
        assert_eq!(inside(1800, 900, 800, 600, a), (1120, 440));
        assert_eq!(inside(100, 100, 800, 600, a), (100, 100));
    }
}
