//! Geçiş animasyonları. Gerçek pencere gizlenir, yerine ekran kartında ölçeklenen canlı
//! kopyası (DWM küçük resmi) yaylı hareketle oynatılır. Kendi parçacığında çalışır;
//! fareyi, klavyeyi ve görüntü aktarımını hiç bekletmez.

use crate::look::{gdi, ACCENT};
use crate::video::{bounds, unveil, veil};
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Pencerede tutulan yer (0..1).
type Grab = (f32, f32);

pub enum Cmd {
    /// Pencere kenara `p` (0..1) kadar bastırılıyor; 0 vazgeçildi demektir.
    Press { hwnd: isize, grab: Grab, p: f32 },
    /// `from` yerinden kenara doğru süzülüp kaybolur; gerçek pencere gizli kalır.
    Leave { hwnd: isize, grab: Grab, from: RECT },
    /// Kenardan belirir. `grab` varsa `Land` gelene kadar imleci izler.
    Arrive { hwnd: isize, grab: Option<Grab> },
    /// İzleme bitti, pencere `to` yerine oturur ve gerçeği görünür.
    Land { hwnd: isize, to: RECT },
    /// Fare geçti: kenarda kısa bir parıltı (`y`: 0..1).
    Pulse { y: f32 },
}

/// Öbür PC sağda mı?
pub static RIGHT: AtomicBool = AtomicBool::new(false);

pub fn send(c: Cmd) {
    static TX: OnceLock<Mutex<Sender<Cmd>>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = channel();
        thread::spawn(move || unsafe { run(rx) });
        Mutex::new(tx)
    });
    let _ = tx.lock().unwrap().send(c);
}

#[derive(Clone, Copy)]
struct Spring {
    v: f32,
    speed: f32,
}

impl Spring {
    fn at(v: f32) -> Spring {
        Spring { v, speed: 0.0 }
    }

    /// `w`: sertlik, `z`: 1 altında hafifçe taşıp geri oturur.
    fn step(&mut self, to: f32, w: f32, z: f32, dt: f32) {
        let n = (dt / 0.002).ceil().max(1.0);
        let h = dt / n;
        for _ in 0..n as u32 {
            self.speed += (w * w * (to - self.v) - 2.0 * z * w * self.speed) * h;
            self.v += self.speed * h;
        }
    }

    fn near(&self, to: f32, by: f32) -> bool {
        (self.v - to).abs() < by && self.speed.abs() < by * 30.0
    }
}

#[derive(Clone, Copy)]
enum Phase {
    /// Basılıyor; gerçek pencereyi izler.
    Press(f32),
    Leave(RECT),
    /// İmleci izler.
    Follow,
    Land(RECT),
}

struct Ghost {
    hwnd: isize,
    thumb: isize,
    grab: Grab,
    phase: Phase,
    since: Instant,
    /// Yana kayma, dikey kayma, en ve boy ölçeği, görünürlük.
    dx: Spring,
    dy: Spring,
    sx: Spring,
    sy: Spring,
    op: Spring,
    last: RECT,
}

impl Drop for Ghost {
    fn drop(&mut self) {
        unsafe { DwmUnregisterThumbnail(self.thumb) };
    }
}

fn side() -> f32 {
    if RIGHT.load(Ordering::Relaxed) { 1.0 } else { -1.0 }
}

fn size(r: &RECT) -> (f32, f32) {
    ((r.right - r.left) as f32, (r.bottom - r.top) as f32)
}

/// Tutulan nokta yerinde kalacak biçimde ölçekler ve kaydırır.
fn shape(b: &RECT, grab: Grab, scale: (f32, f32), shift: (f32, f32)) -> RECT {
    let (w, h) = size(b);
    let l = b.left as f32 + grab.0 * w * (1.0 - scale.0) + shift.0;
    let t = b.top as f32 + grab.1 * h * (1.0 - scale.1) + shift.1;
    RECT {
        left: l.round() as i32,
        top: t.round() as i32,
        right: (l + w * scale.0).round() as i32,
        bottom: (t + h * scale.1).round() as i32,
    }
}

impl Ghost {
    unsafe fn new(host: HWND, hwnd: isize, grab: Grab, phase: Phase) -> Option<Ghost> {
        let mut thumb = 0isize;
        if DwmRegisterThumbnail(host, hwnd as HWND, &mut thumb) != 0 {
            return None;
        }
        Some(Ghost {
            hwnd,
            thumb,
            grab,
            phase,
            since: Instant::now(),
            dx: Spring::at(0.0),
            dy: Spring::at(0.0),
            sx: Spring::at(1.0),
            sy: Spring::at(1.0),
            op: Spring::at(1.0),
            last: bounds(hwnd),
        })
    }

    fn go(&mut self, p: Phase) {
        self.phase = p;
        self.since = Instant::now();
    }

    fn base(&self) -> RECT {
        match self.phase {
            Phase::Press(_) => bounds(self.hwnd),
            Phase::Leave(r) | Phase::Land(r) => r,
            Phase::Follow => {
                let (mut p, (w, h)) = (POINT { x: 0, y: 0 }, size(&bounds(self.hwnd)));
                unsafe { GetCursorPos(&mut p) };
                let (l, t) = (p.x - (self.grab.0 * w) as i32, p.y - (self.grab.1 * h) as i32);
                RECT { left: l, top: t, right: l + w as i32, bottom: t + h as i32 }
            }
        }
    }

    /// Bir kare ilerler; animasyon bittiyse `true`.
    fn step(&mut self, dt: f32) -> bool {
        let b = self.base();
        let age = self.since.elapsed();
        let (dx, sx, sy, op, w, z) = match self.phase {
            Phase::Press(p) => (side() * -10.0 * p, 1.0 - 0.09 * p, 1.0 - 0.045 * p, 1.0, 24.0, 0.75),
            Phase::Leave(_) => (side() * (size(&b).0 * 0.3 + 90.0), 0.88, 0.88, 0.0, 15.0, 1.0),
            Phase::Follow => (0.0, 0.97, 0.97, 1.0, 17.0, 0.78),
            Phase::Land(_) => (0.0, 1.0, 1.0, 1.0, 20.0, 0.78),
        };
        self.dx.step(dx, w, z, dt);
        self.dy.step(0.0, w, z, dt);
        self.sx.step(sx, w, z, dt);
        self.sy.step(sy, w, z, dt);
        self.op.step(op, 16.0, 1.0, dt);
        self.last = shape(&b, self.grab, (self.sx.v, self.sy.v), (self.dx.v, self.dy.v));
        match self.phase {
            Phase::Leave(_) => self.op.v < 0.02 || age > Duration::from_millis(600),
            Phase::Land(_) => {
                let still = self.dx.near(0.0, 0.7) && self.dy.near(0.0, 0.7);
                let full = self.sx.near(1.0, 0.0012) && self.sy.near(1.0, 0.0012) && self.op.v > 0.98;
                (still && full) || age > Duration::from_millis(900)
            }
            _ => false,
        }
    }

    unsafe fn show(&self, origin: (i32, i32)) {
        let mut p: DWM_THUMBNAIL_PROPERTIES = zeroed();
        p.dwFlags = DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_OPACITY;
        let r = self.last;
        p.rcDestination = RECT {
            left: r.left - origin.0,
            top: r.top - origin.1,
            right: r.right - origin.0,
            bottom: r.bottom - origin.1,
        };
        p.opacity = (self.op.v.clamp(0.0, 1.0) * 255.0) as u8;
        p.fVisible = 1;
        // Bazı pencerelerde kopya görünmez kenar payını da içerir; o kısım kesilir.
        let (mut s, mut wr): (SIZE, RECT) = (zeroed(), zeroed());
        let b = bounds(self.hwnd);
        if DwmQueryThumbnailSourceSize(self.thumb, &mut s) == 0
            && GetWindowRect(self.hwnd as HWND, &mut wr) != 0
            && s.cx == wr.right - wr.left
            && s.cx != b.right - b.left
        {
            p.dwFlags |= DWM_TNP_RECTSOURCE;
            p.rcSource = RECT {
                left: b.left - wr.left,
                top: b.top - wr.top,
                right: b.right - wr.left,
                bottom: b.bottom - wr.top,
            };
        }
        DwmUpdateThumbnailProperties(self.thumb, &p);
    }
}

const GLOW_W: i32 = 110;
const GLOW_H: i32 = 640;

/// Kenarda, imlecin hizasında yumuşak ışık.
struct Glow {
    hwnd: HWND,
    dc: HDC,
    right: bool,
    level: Spring,
    y: Spring,
    to: (f32, f32),
    pulse: Option<Instant>,
}

impl Glow {
    unsafe fn new() -> Glow {
        let mut i: BITMAPINFO = zeroed();
        i.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        (i.bmiHeader.biWidth, i.bmiHeader.biHeight) = (GLOW_W, -GLOW_H);
        (i.bmiHeader.biPlanes, i.bmiHeader.biBitCount) = (1, 32);
        let mut bits = null_mut();
        let dc = CreateCompatibleDC(null_mut());
        let bmp = CreateDIBSection(dc, &i, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        SelectObject(dc, bmp);
        let right = RIGHT.load(Ordering::Relaxed);
        let c = gdi(ACCENT);
        let rgb = [c & 255, c >> 8 & 255, c >> 16 & 255];
        if !bits.is_null() {
            let px = std::slice::from_raw_parts_mut(bits as *mut u32, (GLOW_W * GLOW_H) as usize);
            for y in 0..GLOW_H {
                for x in 0..GLOW_W {
                    let a = glow_at(if right { GLOW_W - 1 - x } else { x }, y);
                    let m = |v: u32| (v as f32 * a) as u32;
                    px[(y * GLOW_W + x) as usize] =
                        ((a * 255.0) as u32) << 24 | m(rgb[0]) << 16 | m(rgb[1]) << 8 | m(rgb[2]);
                }
            }
        }
        Glow {
            hwnd: window("YanyanaIsik", WS_EX_LAYERED),
            dc,
            right,
            level: Spring::at(0.0),
            y: Spring::at(0.0),
            to: (0.0, 0.0),
            pulse: None,
        }
    }

    fn set(&mut self, level: f32, y: f32) {
        if self.level.v < 0.02 {
            self.y = Spring::at(y);
        }
        self.to = (level, y);
    }

    /// Hâlâ görünüyorsa `true`.
    unsafe fn step(&mut self, dt: f32) -> bool {
        let mut to = self.to.0;
        if let Some(t) = self.pulse {
            if t.elapsed() < Duration::from_millis(130) {
                to = to.max(0.5);
            } else {
                self.pulse = None;
            }
        }
        self.level.step(to, if to > self.level.v { 26.0 } else { 9.0 }, 1.0, dt);
        self.y.step(self.to.1, 22.0, 1.0, dt);
        if to == 0.0 && self.level.v < 0.01 {
            self.level = Spring::at(0.0);
            ShowWindow(self.hwnd, SW_HIDE);
            return false;
        }
        let (l, _, r, _) = screen();
        let at = POINT { x: if self.right { r - GLOW_W } else { l }, y: self.y.v as i32 - GLOW_H / 2 };
        let (s, z) = (SIZE { cx: GLOW_W, cy: GLOW_H }, POINT { x: 0, y: 0 });
        let f = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (self.level.v.clamp(0.0, 1.0) * 255.0) as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        UpdateLayeredWindow(self.hwnd, null_mut(), &at, &s, self.dc, &z, 0, &f, ULW_ALPHA);
        ShowWindow(self.hwnd, SW_SHOWNA);
        true
    }
}

/// Işığın bir noktadaki yoğunluğu: kenarda ince parlak çizgi, içeri doğru sönen hale.
fn glow_at(x: i32, y: i32) -> f32 {
    let v = (y as f32 / GLOW_H as f32 - 0.5) * 2.0;
    let fall = (1.0 - v * v).max(0.0).powi(2);
    let h = x as f32 / GLOW_W as f32;
    let halo = (1.0 - h).powi(3) * 0.42;
    let core = (1.0 - x as f32 / 5.0).max(0.0) * 0.58;
    (halo + core) * fall
}

/// Sanal ekran: sol, üst, sağ, alt.
fn screen() -> (i32, i32, i32, i32) {
    unsafe {
        let (l, t) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
        (l, t, l + GetSystemMetrics(SM_CXVIRTUALSCREEN), t + GetSystemMetrics(SM_CYVIRTUALSCREEN))
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

unsafe fn window(name: &str, ex: u32) -> HWND {
    let n = wide(name);
    let mut c: WNDCLASSW = zeroed();
    c.lpfnWndProc = Some(DefWindowProcW);
    c.hInstance = GetModuleHandleW(null());
    c.lpszClassName = n.as_ptr();
    RegisterClassW(&c);
    let ex = ex | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT;
    CreateWindowExW(ex, n.as_ptr(), null(), WS_POPUP, 0, 0, 1, 1, null_mut(), null_mut(), c.hInstance, null())
}

/// Windows'ta "animasyon efektleri" kapalıysa hareketler atlanır.
fn wanted() -> bool {
    let mut on: BOOL = 1;
    unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, &mut on as *mut _ as *mut _, 0) };
    on != 0
}

unsafe fn run(rx: Receiver<Cmd>) {
    let host = window("YanyanaSahne", WS_EX_LAYERED | WS_EX_NOREDIRECTIONBITMAP);
    SetLayeredWindowAttributes(host, 0, 255, LWA_ALPHA);
    let mut glow = Glow::new();
    let mut ghost: Option<Ghost> = None;
    let mut lit = false;
    let mut at = Instant::now();
    loop {
        if ghost.is_none() && !lit {
            ShowWindow(host, SW_HIDE);
            match rx.recv() {
                Ok(c) => apply(c, host, &mut ghost, &mut glow),
                Err(_) => return,
            }
            at = Instant::now();
        }
        while let Ok(c) = rx.try_recv() {
            apply(c, host, &mut ghost, &mut glow);
        }
        let mut m: MSG = zeroed();
        while PeekMessageW(&mut m, null_mut(), 0, 0, PM_REMOVE) != 0 {
            DispatchMessageW(&m);
        }
        let dt = at.elapsed().as_secs_f32().min(0.05);
        at = Instant::now();
        if let Some(g) = &mut ghost {
            let gone = IsWindow(g.hwnd as HWND) == 0;
            // Bırakma haberi hiç gelmezse pencere gizli kalmasın.
            if matches!(g.phase, Phase::Follow) && g.since.elapsed() > Duration::from_secs(30) {
                g.go(Phase::Land(bounds(g.hwnd)));
            }
            let mut end = g.step(if wanted() { dt } else { 1.0 }) || gone;
            if let Phase::Press(p) = g.phase {
                end |= p == 0.0 && g.sx.near(1.0, 0.002);
            }
            let (l, t, ..) = screen();
            g.show((l, t));
            if end {
                if !matches!(g.phase, Phase::Leave(_)) && !gone {
                    unveil(g.hwnd);
                    DwmFlush(); // gerçeği görünmeden kopyası kalkmasın
                    DwmFlush();
                }
                ghost = None;
            }
        }
        lit = glow.step(dt);
        if DwmFlush() != 0 {
            thread::sleep(Duration::from_millis(8));
        }
    }
}

/// Kopyayı gerçek pencerenin üstünde gösterir, sonra gerçeğini gizler.
unsafe fn cover(host: HWND, g: &Ghost) {
    let (l, t, r, b) = screen();
    g.show((l, t));
    SetWindowPos(host, HWND_TOPMOST, l, t, r - l, b - t, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    DwmFlush();
    veil(g.hwnd);
}

unsafe fn apply(c: Cmd, host: HWND, ghost: &mut Option<Ghost>, glow: &mut Glow) {
    let cursor_y = || {
        let mut p = POINT { x: 0, y: 0 };
        GetCursorPos(&mut p);
        p.y as f32
    };
    // Başka bir pencerenin yarım kalan animasyonu gerçek pencereyi gizli bırakmasın.
    let other = |ghost: &mut Option<Ghost>, hwnd: isize| {
        if ghost.as_ref().is_some_and(|g| g.hwnd != hwnd) {
            let g = ghost.take().unwrap();
            if !matches!(g.phase, Phase::Leave(_)) {
                unveil(g.hwnd);
            }
        }
    };
    match c {
        Cmd::Press { hwnd, grab, p } => {
            glow.set(p, cursor_y());
            other(ghost, hwnd);
            match ghost {
                Some(g) if matches!(g.phase, Phase::Press(_)) => g.phase = Phase::Press(p),
                Some(_) => {}
                None if p > 0.0 => {
                    *ghost = Ghost::new(host, hwnd, grab, Phase::Press(p));
                    if let Some(g) = ghost {
                        cover(host, g);
                    }
                }
                None => {}
            }
        }
        Cmd::Leave { hwnd, grab, from } => {
            glow.set(0.0, cursor_y());
            glow.pulse = Some(Instant::now());
            other(ghost, hwnd);
            if let Some(g) = ghost {
                g.go(Phase::Leave(from));
                return;
            }
            *ghost = Ghost::new(host, hwnd, grab, Phase::Leave(from));
            match ghost {
                Some(g) => {
                    g.last = from;
                    cover(host, g);
                }
                None => {
                    veil(hwnd);
                }
            }
        }
        Cmd::Arrive { hwnd, grab } => {
            other(ghost, hwnd);
            *ghost = None;
            let phase = if grab.is_some() { Phase::Follow } else { Phase::Land(bounds(hwnd)) };
            let Some(mut g) = Ghost::new(host, hwnd, grab.unwrap_or((0.5, 0.5)), phase) else {
                return unveil(hwnd);
            };
            // Tutulan pencere imlecin altında, tutulmayan kenardan gelir.
            g.dx = Spring::at(side() * if grab.is_some() { 70.0 } else { 260.0 });
            (g.sx, g.sy) = (Spring::at(0.86), Spring::at(0.86));
            g.op = Spring::at(0.0);
            g.step(0.0);
            cover(host, &g);
            *ghost = Some(g);
        }
        Cmd::Land { hwnd, to } => {
            if let Some(g) = ghost.as_mut().filter(|g| g.hwnd == hwnd && matches!(g.phase, Phase::Follow)) {
                // Son göründüğü yerden kesintisiz devam et.
                let b = g.base();
                g.dx.v += (b.left - to.left) as f32;
                g.dy.v += (b.top - to.top) as f32;
                g.go(Phase::Land(to));
            }
        }
        Cmd::Pulse { y } => {
            let (_, t, _, b) = screen();
            glow.set(glow.to.0, t as f32 + y * (b - t) as f32);
            glow.pulse = Some(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn springs_settle_quickly_at_any_frame_rate() {
        for hz in [30.0, 60.0, 144.0f32] {
            let mut s = Spring::at(0.0);
            let mut top = 0.0f32;
            for _ in 0..(hz * 0.5) as u32 {
                s.step(100.0, 20.0, 0.78, 1.0 / hz);
                top = top.max(s.v);
            }
            assert!(s.near(100.0, 0.7), "{hz}: {}", s.v);
            assert!(top < 103.0, "fazla sallanıyor: {top}");
        }
    }

    #[test]
    fn grabbed_point_stays_under_the_cursor() {
        let b = RECT { left: 100, top: 50, right: 900, bottom: 650 };
        let r = shape(&b, (0.25, 0.1), (0.9, 0.9), (0.0, 0.0));
        assert_eq!((r.left + (r.right - r.left) / 4, r.top + (r.bottom - r.top) / 10), (300, 110));
        let same = shape(&b, (0.3, 0.3), (1.0, 1.0), (0.0, 0.0));
        assert_eq!((same.left, same.top, same.right, same.bottom), (100, 50, 900, 650));
    }

    #[test]
    fn glow_fades_away_from_the_edge() {
        let m = GLOW_H / 2;
        assert!(glow_at(0, m) > 0.9 && glow_at(GLOW_W - 1, m) < 0.01 && glow_at(0, 0) < 0.01);
        assert!((0..GLOW_W - 1).all(|x| glow_at(x, m) >= glow_at(x + 1, m)));
    }

    /// Ekranın bir bölümünü dosyaya yazar.
    unsafe fn shot(name: &str, r: RECT) {
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let screen = GetDC(null_mut());
        let mut i: BITMAPINFO = zeroed();
        i.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        (i.bmiHeader.biWidth, i.bmiHeader.biHeight) = (w, h);
        (i.bmiHeader.biPlanes, i.bmiHeader.biBitCount) = (1, 32);
        let (mut bits, dc) = (null_mut(), CreateCompatibleDC(screen));
        let bmp = CreateDIBSection(dc, &i, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        let old = SelectObject(dc, bmp);
        BitBlt(dc, 0, 0, w, h, screen, r.left, r.top, SRCCOPY);
        GdiFlush();
        let n = (w * h * 4) as u32;
        let mut f = b"BM".to_vec();
        [54 + n, 0, 54].iter().for_each(|v| f.extend(v.to_le_bytes()));
        i.bmiHeader.biSizeImage = n;
        f.extend(std::slice::from_raw_parts(&i.bmiHeader as *const _ as *const u8, 40));
        f.extend(std::slice::from_raw_parts(bits as *const u8, n as usize));
        std::fs::write(name, f).unwrap();
        SelectObject(dc, old);
        DeleteObject(bmp);
        DeleteDC(dc);
        ReleaseDC(null_mut(), screen);
    }

    /// Animasyonları gerçek ekranda oynatıp resimlerini alır; YANYANA_RESIM klasör ister.
    #[test]
    #[ignore]
    fn show_reel() {
        use windows_sys::Win32::UI::HiDpi::*;
        let dir = std::env::var("YANYANA_RESIM").unwrap();
        unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let (tx, rx) = channel();
            thread::spawn(move || {
                let c = wide("STATIC");
                let text = wide("  Yanyana animasyon denemesi");
                let h = CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOPMOST, c.as_ptr(), text.as_ptr(), WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    10, 200, 620, 400, null_mut(), null_mut(), null_mut(), null(),
                );
                tx.send(h as isize).unwrap();
                let mut m: MSG = zeroed();
                while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
                    DispatchMessageW(&m);
                }
            });
            let h = rx.recv().unwrap();
            thread::sleep(Duration::from_millis(600));
            let ex = || GetWindowLongPtrW(h as HWND, GWL_EXSTYLE);
            let before = ex();
            let area = RECT { left: 0, top: 100, right: 760, bottom: 700 };
            let (from, grab) = (bounds(h), (0.3, 0.05));
            let wait = |ms| thread::sleep(Duration::from_millis(ms));
            shot(&format!("{dir}\\0.bmp"), area);
            for i in 1..=20 {
                send(Cmd::Press { hwnd: h, grab, p: i as f32 / 20.0 });
                wait(15);
            }
            wait(150);
            shot(&format!("{dir}\\1-bas.bmp"), area);
            send(Cmd::Press { hwnd: h, grab, p: 0.0 });
            wait(900);
            assert_eq!(ex(), before, "vazgeçince pencere geri gelmeli");
            shot(&format!("{dir}\\2-vazgec.bmp"), area);
            send(Cmd::Leave { hwnd: h, grab, from });
            wait(110);
            shot(&format!("{dir}\\3-git.bmp"), area);
            wait(900);
            assert!(ex() != before, "gidince gizli kalmalı");
            shot(&format!("{dir}\\4-gitti.bmp"), area);
            send(Cmd::Arrive { hwnd: h, grab: None });
            wait(90);
            shot(&format!("{dir}\\5-gel.bmp"), area);
            wait(1200);
            assert_eq!(ex(), before, "gelince görünmeli");
            shot(&format!("{dir}\\6-geldi.bmp"), area);
            PostMessageW(h as HWND, WM_CLOSE, 0, 0);
        }
    }
}