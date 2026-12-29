//! Windows tarafı: fare/klavye dinleme, uygulama, simge.

use crate::lang::t;
use crate::anim::{self, Cmd};
use crate::engine::{Action, Engine, Mode, Rect, Side, PUSH};
use crate::net::{Event, Net};
use crate::proto::Msg;
use crate::files::Hub;
use crate::look::make_icon;
use crate::video::{bounds, restore_leftover, Ctl, Video, WM_CTL};
use crate::viewer;
use crate::{audio, clip, log, panel, Config};
use std::cell::{Cell, RefCell};
use std::mem::{size_of, zeroed};
use std::net::TcpListener;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::NetworkManagement::WiFi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Magnification::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Kendi ürettiğimiz girdiyi tanımak için.
const MAGIC: usize = 0x4B4F_5052;
const WM_NET: u32 = WM_APP + 1;
const WM_TRAY: u32 = WM_APP + 2;
const TICK_MS: u32 = 100;
const REHOOK_EVERY: Duration = Duration::from_secs(30);
const MENU_EXIT: usize = 1;
const MENU_OPEN: usize = 2;
/// Geri gelen pencerenin imleci izlemesi için zamanlayıcı.
const T_FOLLOW: usize = 2;
/// Ctrl+Alt+Ok kısayolları.
const KEY_LEFT: i32 = 1;
const KEY_RIGHT: i32 = 2;
/// Başka bir süreçten: verilen pencereyi öbür PC'de göster.
const WM_SHOW: u32 = WM_APP + 3;

struct App {
    engine: Engine,
    net: Net,
    events: Receiver<Event>,
    session: Option<u64>,
    hwnd: HWND,
    hooks: [HHOOK; 2],
    hooked_at: Instant,
    inject_warned: Option<Instant>,
    /// Son uygulanan yer. Windows imleci biraz geç güncelleyebilir; hızlı harekette
    /// eski yeri okuyup hareket kaybetmemek için kendi bildiğimizi kullanırız.
    placed: Option<((i32, i32), Instant)>,
    wifi: Option<Wifi>,
    panel: panel::Handle,
    video: Arc<Video>,
    /// İmleci izleyen pencere ve tutulan yeri.
    follow: Option<(isize, f32, f32)>,
    /// Kullanan kişi öbür ekranda: burada ikinci bir imleç görünmesin.
    cursor_off: bool,
    side: Side,
    /// Kenara bastırılan pencere, tutulan yeri ve bastırma miktarı.
    pressing: Option<(isize, f32, f32)>,
    pushed: i32,
    icons: [HICON; 2],
    test: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    /// Öbür PC kullanılırken imlecin park yeri.
    static PARKED: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
    /// Uygulama başka bir işin ortasındayken gelen hareket; ilk fırsatta gönderilir.
    static LATE: Cell<(i32, i32)> = const { Cell::new((0, 0)) };
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

pub fn now() -> String {
    let mut t: SYSTEMTIME = unsafe { zeroed() };
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t) };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

pub fn error_box(s: &str) {
    unsafe { MessageBoxW(null_mut(), wide(s).as_ptr(), wide("Yanyana").as_ptr(), MB_ICONERROR | MB_OK) };
}

fn screen() -> Rect {
    unsafe {
        let (l, t) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
        Rect { l, t, r: l + GetSystemMetrics(SM_CXVIRTUALSCREEN), b: t + GetSystemMetrics(SM_CYVIRTUALSCREEN) }
    }
}

fn cursor() -> Option<(i32, i32)> {
    let mut p = POINT { x: 0, y: 0 };
    (unsafe { GetCursorPos(&mut p) } != 0).then_some((p.x, p.y))
}

/// Fareyle başlığından tutulup taşınan pencere ve tutulan yeri (0..1).
fn dragged() -> Option<(isize, f32, f32)> {
    if viewer::SIZING.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    unsafe {
        let mut g: GUITHREADINFO = zeroed();
        g.cbSize = size_of::<GUITHREADINFO>() as u32;
        if GetGUIThreadInfo(0, &mut g) == 0 || g.flags & GUI_INMOVESIZE == 0 || g.hwndMoveSize.is_null() {
            return None;
        }
        let h = g.hwndMoveSize;
        let mut pid = 0;
        GetWindowThreadProcessId(h, &mut pid);
        if pid == GetCurrentProcessId() {
            // Kendi pencerelerimizden yalnızca öbür PC'nin görüntüsü taşınabilir.
            let mut c = [0u16; 32];
            let n = GetClassNameW(h, c.as_mut_ptr(), 32) as usize;
            if String::from_utf16_lossy(&c[..n]) != viewer::CLASS {
                return None;
            }
        }
        let (r, (x, y)) = (bounds(h as isize), cursor()?);
        // Kenardan tutulmuşsa taşınmıyor, boyutlandırılıyor.
        let moving = x - r.left > 8 && r.right - x > 8 && (0..90).contains(&(y - r.top));
        let (w, t) = ((r.right - r.left).max(1) as f32, (r.bottom - r.top).max(1) as f32);
        moving.then_some((h as isize, (x - r.left) as f32 / w, (y - r.top) as f32 / t))
    }
}

/// Oyun gibi fareyi kendine alan bir program varsa geçiş yapma.
fn crossing_blocked(s: Rect) -> bool {
    unsafe {
        let mut state = 0;
        if SHQueryUserNotificationState(&mut state) == 0 && state == QUNS_RUNNING_D3D_FULL_SCREEN {
            return true;
        }
        let mut ci: CURSORINFO = zeroed();
        ci.cbSize = size_of::<CURSORINFO>() as u32;
        if GetCursorInfo(&mut ci) != 0 && ci.flags == 0 {
            return true;
        }
        let mut c: RECT = zeroed();
        GetClipCursor(&mut c) != 0 && (c.left > s.l || c.right < s.r)
    }
}

/// Wi-Fi kartına canlı yayın yapıldığını söyler: uyku ve arka plan taraması gecikmesi azalır.
/// Yalnızca bu nesne yaşadığı sürece geçerlidir, kalıcı ayar değiştirmez.
struct Wifi(HANDLE);

impl Wifi {
    fn keep_awake() -> Option<Wifi> {
        unsafe {
            let (mut ver, mut h) = (0, null_mut());
            if WlanOpenHandle(2, null(), &mut ver, &mut h) != 0 {
                return None;
            }
            let w = Wifi(h);
            let mut list: *mut WLAN_INTERFACE_INFO_LIST = null_mut();
            if WlanEnumInterfaces(h, null(), &mut list) != 0 {
                return None;
            }
            let on: BOOL = 1;
            for i in 0..(*list).dwNumberOfItems as usize {
                let info = (*list).InterfaceInfo.as_ptr().add(i);
                let r = WlanSetInterface(
                    h,
                    &(*info).InterfaceGuid,
                    wlan_intf_opcode_media_streaming_mode,
                    size_of::<BOOL>() as u32,
                    &on as *const BOOL as *const _,
                    null(),
                );
                log(&tf!("wifi düşük gecikme: {}", "wifi low latency: {}", if r == 0 { "ok".into() } else { format!("({r})") }));
            }
            WlanFreeMemory(list as *const _);
            Some(w)
        }
    }
}

impl Drop for Wifi {
    fn drop(&mut self) {
        unsafe { WlanCloseHandle(self.0, null()) };
    }
}

/// Piksel -> 0..65535 aralığı; Windows'un geri çevirmesinde aynı piksele denk gelir.
fn norm(v: i32, start: i32, len: i32) -> i32 {
    let len = len.max(1) as i64;
    (((v - start) as i64 * 65536 + len - 1) / len).clamp(0, 65535) as i32
}

fn mouse_input(dx: i32, dy: i32, data: i32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: MAGIC },
        },
    }
}

fn key_input(vk: u16, scan: u16, ext: bool, down: bool) -> INPUT {
    // Pause/NumLock aynı tarama kodunu paylaşır; kodu olmayan tuşlar da vk ile gider.
    let by_vk = scan == 0 || vk == VK_PAUSE || vk == VK_NUMLOCK;
    // Sağ Shift "uzatılmış" görünür ama tarama kodu öyle değildir.
    let ext = ext && scan != 0x36;
    let mut flags = if by_vk { 0 } else { KEYEVENTF_SCANCODE };
    if ext {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: if by_vk { vk } else { 0 }, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: MAGIC },
        },
    }
}

impl App {
    fn position(&self) -> Option<(i32, i32)> {
        match self.placed {
            Some((p, t)) if t.elapsed() < Duration::from_millis(60) => Some(p),
            _ => cursor(),
        }
    }

    fn inject(&mut self, i: INPUT) -> bool {
        // Başarısız olabilir (yönetici izni penceresi, kilit ekranı). Bağlantıyı asla etkilemez.
        let ok = unsafe { SendInput(1, &i, size_of::<INPUT>() as i32) } != 0;
        if !ok
            && self.inject_warned.is_none_or(|t| t.elapsed() > Duration::from_secs(10))
        {
            log(t("girdi uygulanamadı (yönetici penceresi veya kilit ekranı olabilir)", "could not apply input (administrator window or lock screen?)"));
            self.inject_warned = Some(Instant::now());
        }
        ok
    }

    fn apply(&mut self, acts: Vec<Action>) {
        for a in acts {
            match a {
                Action::Send(m) => {
                    self.net.send(m);
                    if let Msg::Enter { y } | Msg::Leave { y } = m {
                        anim::send(Cmd::Pulse { y: y as f32 / 65535.0 });
                        self.show_cursor(false);
                    }
                }
                Action::Hold { x, y } => unsafe {
                    SetCursorPos(x, y);
                },
                Action::Park { x, y } => unsafe {
                    PARKED.set(Some((x, y)));
                    SetWindowPos(self.hwnd, HWND_TOPMOST, x - 8, y - 8, 16, 16, SWP_NOACTIVATE | SWP_SHOWWINDOW);
                    SetCursorPos(x, y);
                    self.show_cursor(false);
                },
                Action::Unpark => unsafe {
                    PARKED.set(None);
                    ShowWindow(self.hwnd, SW_HIDE);
                    self.show_cursor(true);
                },
                Action::MoveCursor { x, y } => {
                    self.place_cursor(x, y);
                    self.show_cursor(true);
                }
                Action::Inject(Msg::Button { btn, down }) => {
                    let (flags, data) = match (btn, down) {
                        (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                        (0, false) => (MOUSEEVENTF_LEFTUP, 0),
                        (1, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                        (1, false) => (MOUSEEVENTF_RIGHTUP, 0),
                        (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                        (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                        (n, true) => (MOUSEEVENTF_XDOWN, n as i32 - 2),
                        (n, false) => (MOUSEEVENTF_XUP, n as i32 - 2),
                    };
                    self.inject(mouse_input(0, 0, data, flags));
                }
                Action::Inject(Msg::Wheel { delta, horizontal }) => {
                    let f = if horizontal { MOUSEEVENTF_HWHEEL } else { MOUSEEVENTF_WHEEL };
                    self.inject(mouse_input(0, 0, delta as i32, f));
                }
                Action::Inject(Msg::Key { vk, scan, ext, down }) => {
                    self.inject(key_input(vk, scan, ext, down));
                }
                Action::Inject(_) => {}
                Action::Carry => {
                    if let Some((h, gx, gy)) = dragged() {
                        anim::send(Cmd::Leave { hwnd: h, grab: (gx, gy), from: bounds(h) });
                        // Esc taşımayı iptal eder: pencere yerine döner, kenara yaslanmaz.
                        self.inject(key_input(VK_ESCAPE, 1, false, true));
                        self.inject(key_input(VK_ESCAPE, 1, false, false));
                        self.inject(mouse_input(0, 0, 0, MOUSEEVENTF_LEFTUP));
                        self.video.carry(h, gx, gy);
                    }
                }
            }
        }
        self.net.set_active(self.engine.mode != Mode::Local);
        self.press();
    }

    /// İmleci bu PC'de bütün pencerelerin üstünde gizler. Program kapanırsa Windows geri getirir.
    fn show_cursor(&mut self, on: bool) {
        if self.cursor_off == on {
            self.cursor_off = !on;
            unsafe { MagShowSystemCursor(on as BOOL) };
        }
    }

    fn place_cursor(&mut self, x: i32, y: i32) {
        let s = self.engine.screen;
        let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
        let ok = self.inject(mouse_input(norm(x, s.l, s.r - s.l), norm(y, s.t, s.b - s.t), 0, flags));
        self.placed = ok.then(|| ((x, y), Instant::now()));
    }

    /// Pencere kenara bastırıldıkça esner ve kenar parlar.
    fn press(&mut self) {
        let p = self.engine.push;
        if p == self.pushed {
            return;
        }
        self.pushed = p;
        if p <= 0 {
            if let Some((hwnd, gx, gy)) = self.pressing.take() {
                anim::send(Cmd::Press { hwnd, grab: (gx, gy), p: 0.0 });
            }
            return;
        }
        if self.pressing.is_none() {
            self.pressing = dragged();
        }
        if let Some((hwnd, gx, gy)) = self.pressing {
            anim::send(Cmd::Press { hwnd, grab: (gx, gy), p: (p as f32 / PUSH as f32).min(1.0) });
            if p > PUSH / 3 {
                self.video.prepare(hwnd);
            }
        }
    }
    /// Öbür ekranda duran penceremize oradan gelen fare ve klavye.
    fn control(&mut self) {
        while let Some(c) = self.video.next_ctl() {
            // Bu PC öbürünün faresiyle doğrudan kullanılıyorsa imleci ona bırak.
            let free = self.engine.mode != Mode::Controlled;
            match c {
                Ctl::At { x, y } if free => {
                    if let Mode::Remote { .. } = self.engine.mode {
                        self.engine.parked_at(x, y);
                        PARKED.set(Some((x, y)));
                        unsafe { ShowWindow(self.hwnd, SW_HIDE) };
                    }
                    self.show_cursor(false);
                    self.place_cursor(x, y);
                }
                Ctl::Button { btn, down } if free || !down => self.apply(vec![Action::Inject(Msg::Button { btn, down })]),
                Ctl::Wheel { delta, horizontal } if free => self.apply(vec![Action::Inject(Msg::Wheel { delta, horizontal })]),
                Ctl::Key { vk, scan, ext, down } if free || !down => {
                    self.apply(vec![Action::Inject(Msg::Key { vk, scan, ext, down })])
                }
                Ctl::Away => {
                    let acts = self.engine.park();
                    self.apply(acts);
                }
                Ctl::Follow { hwnd, gx, gy } => {
                    self.follow = Some((hwnd, gx, gy));
                    unsafe { SetTimer(self.hwnd, T_FOLLOW, 10, None) };
                }
                Ctl::Drop => self.end_follow(),
                _ => {}
            }
        }
    }

    /// Pencerenin görünen yeni yerini verir.
    fn follow_cursor(&self, last: bool) -> Option<RECT> {
        let ((h, gx, gy), (x, y)) = (self.follow?, cursor()?);
        unsafe {
            // Pencerenin görünmeyen kenar payı.
            let (b, mut r) = (bounds(h), zeroed::<RECT>());
            GetWindowRect(h as HWND, &mut r);
            let (w, t) = (b.right - b.left, b.bottom - b.top);
            let (mut x, mut y) = (x - (gx * w as f32) as i32, y - (gy * t as f32) as i32);
            if last {
                let mut a: RECT = zeroed();
                SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut a as *mut _ as *mut _, 0);
                (x, y) = viewer::inside(x, y, w, t, a);
            }
            let f = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
            SetWindowPos(h as HWND, null_mut(), x + r.left - b.left, y + r.top - b.top, 0, 0, f);
            Some(RECT { left: x, top: y, right: x + w, bottom: y + t })
        }
    }

    fn end_follow(&mut self) {
        if let Some((hwnd, ..)) = self.follow {
            let to = self.follow_cursor(true).unwrap_or_else(|| bounds(hwnd));
            anim::send(Cmd::Land { hwnd, to });
            self.follow = None;
            unsafe { KillTimer(self.hwnd, T_FOLLOW) };
        }
    }

    fn drain_net(&mut self) {
        while let Ok(e) = self.events.try_recv() {
            let acts = match e {
                Event::Up(id) => {
                    log(t("bağlandı", "connected"));
                    self.session = Some(id);
                    self.wifi = None;
                    self.wifi = Wifi::keep_awake();
                    self.tray(NIM_MODIFY);
                    self.engine.set_connected(true)
                }
                Event::Down(id) if self.session == Some(id) => {
                    log(t("bağlantı koptu, yeniden denenecek", "connection lost, will retry"));
                    self.session = None;
                    self.show_cursor(true);
                    self.tray(NIM_MODIFY);
                    self.engine.set_connected(false)
                }
                Event::Clip(_) => continue, // pano iş parçacığına gider
                Event::Msg(id, m) if self.session == Some(id) => {
                    if let Msg::Enter { y } | Msg::Leave { y } = m {
                        anim::send(Cmd::Pulse { y: y as f32 / 65535.0 });
                    }
                    self.engine.on_msg(m, self.position())
                }
                _ => continue,
            };
            self.apply(acts);
        }
    }

    /// Araya sıkışan hareketleri gönderir.
    fn send_late(&mut self) {
        let (dx, dy) = LATE.take();
        if (dx, dy) != (0, 0) && matches!(self.engine.mode, Mode::Remote { .. }) {
            self.net.send(Msg::Move { dx, dy });
        }
    }

    fn tick(&mut self) {
        self.send_late();
        self.engine.screen = screen();
        let was = self.engine.mode;
        let acts = self.engine.tick(cursor());
        if was != self.engine.mode {
            log(t("fare bu PC'ye bırakıldı: imleç başka bir program tarafından oynatıldı", "mouse returned to this PC: another program moved the cursor"));
        }
        self.apply(acts);
        // Windows yavaş kalan dinleyiciyi haber vermeden kaldırabilir; düzenli yenile.
        if self.engine.mode == Mode::Local && self.hooked_at.elapsed() > REHOOK_EVERY {
            self.hook();
        }
    }

    fn hook(&mut self) -> bool {
        unsafe {
            for h in self.hooks {
                if !h.is_null() {
                    UnhookWindowsHookEx(h);
                }
            }
            let m = GetModuleHandleW(null());
            self.hooks = [
                SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), m, 0),
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_proc), m, 0),
            ];
        }
        self.hooked_at = Instant::now();
        self.hooks.iter().all(|h| !h.is_null())
    }

    fn tray(&self, op: NOTIFY_ICON_MESSAGE) {
        unsafe {
            let mut d: NOTIFYICONDATAW = zeroed();
            d.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            d.hWnd = self.hwnd;
            d.uID = 1;
            d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
            d.uCallbackMessage = WM_TRAY;
            d.hIcon = self.icons[self.session.is_some() as usize];
            let tip = if self.session.is_some() { t("Yanyana: bağlı", "Yanyana: connected") } else { t("Yanyana: bağlantı bekleniyor", "Yanyana: waiting for connection") };
            for (a, b) in d.szTip.iter_mut().zip(wide(tip)) {
                *a = b;
            }
            Shell_NotifyIconW(op, &d);
        }
    }
}

/// Uygulama başka bir işin ortasındaysa (iç içe çağrı) hiçbir şey yapmaz.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

fn skip(injected: bool, extra: usize) -> bool {
    injected && (extra == MAGIC || !with_app(|a| a.test).unwrap_or(false))
}

unsafe extern "system" fn mouse_proc(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code >= 0 {
        let i = &*(l as *const MSLLHOOKSTRUCT);
        // Bu PC'nin kendi faresi oynadı: imleci hemen geri ver.
        if w as u32 == WM_MOUSEMOVE && i.dwExtraInfo != MAGIC {
            with_app(|a| {
                if a.cursor_off && a.engine.mode == Mode::Local {
                    a.show_cursor(true);
                }
            });
        }
        if !skip(i.flags & LLMHF_INJECTED != 0, i.dwExtraInfo) {
            let hi = (i.mouseData >> 16) as u16;
            let x = if hi == 2 { 4 } else { 3 };
            let swallow = with_app(|a| {
                a.send_late();
                let s = a.engine.screen;
                let (swallow, acts) = match w as u32 {
                    WM_MOUSEMOVE => a.engine.mouse_move(i.pt.x, i.pt.y, || crossing_blocked(s)),
                    WM_LBUTTONDOWN => a.engine.mouse_button(0, true),
                    WM_LBUTTONUP => a.engine.mouse_button(0, false),
                    WM_RBUTTONDOWN => a.engine.mouse_button(1, true),
                    WM_RBUTTONUP => a.engine.mouse_button(1, false),
                    WM_MBUTTONDOWN => a.engine.mouse_button(2, true),
                    WM_MBUTTONUP => a.engine.mouse_button(2, false),
                    WM_XBUTTONDOWN => a.engine.mouse_button(x, true),
                    WM_XBUTTONUP => a.engine.mouse_button(x, false),
                    WM_MOUSEWHEEL => a.engine.wheel(hi as i16, false),
                    WM_MOUSEHWHEEL => a.engine.wheel(hi as i16, true),
                    _ => (false, vec![]),
                };
                a.apply(acts);
                if w as u32 == WM_LBUTTONUP {
                    a.video.dropped();
                    a.end_follow();
                }
                swallow
            });
            if swallow == Some(true) {
                return 1;
            }
            // Uygulama meşgul: hareketi kaçırma, imleci de park yerinden kaydırma.
            if let (None, Some(p), WM_MOUSEMOVE) = (swallow, PARKED.get(), w as u32) {
                let (dx, dy) = (i.pt.x - p.0, i.pt.y - p.1);
                if dx.abs() + dy.abs() < 300 {
                    let l = LATE.get();
                    LATE.set((l.0 + dx, l.1 + dy));
                }
                return 1;
            }
        }
    }
    CallNextHookEx(null_mut(), code, w, l)
}

unsafe extern "system" fn key_proc(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code >= 0 {
        let i = &*(l as *const KBDLLHOOKSTRUCT);
        if !skip(i.flags & LLKHF_INJECTED != 0, i.dwExtraInfo) {
            let swallow = with_app(|a| {
                let down = i.flags & LLKHF_UP == 0;
                let (swallow, acts) =
                    a.engine.key(i.vkCode as u16, i.scanCode as u16, i.flags & LLKHF_EXTENDED != 0, down);
                a.apply(acts);
                swallow
            });
            if swallow == Some(true) {
                return 1;
            }
        }
    }
    CallNextHookEx(null_mut(), code, w, l)
}

unsafe extern "system" fn wnd_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_NET => {
            with_app(|a| a.drain_net());
            0
        }
        WM_CTL => {
            with_app(|a| a.control());
            0
        }
        WM_TIMER if w == T_FOLLOW => {
            with_app(|a| a.follow_cursor(false));
            0
        }
        WM_TIMER => {
            with_app(|a| {
                a.control();
                a.drain_net();
                a.tick()
            });
            0
        }
        WM_HOTKEY => {
            // Ok öbür PC'yi gösteriyorsa öndeki pencere gider, tersi canlı pencereyi geri getirir.
            let to_right = w as i32 == KEY_RIGHT;
            let front = GetForegroundWindow() as isize;
            with_app(|a| {
                if to_right == (a.side == Side::Right) {
                    a.video.throw(front);
                } else {
                    a.video.bring_back();
                }
            });
            0
        }
        WM_SHOW => {
            with_app(|a| a.video.give(w as isize, None));
            0
        }
        WM_SETCURSOR => {
            SetCursor(null_mut());
            1
        }
        WM_TRAY if l as u32 == WM_LBUTTONUP => {
            with_app(|a| a.panel.toggle());
            0
        }
        WM_TRAY if l as u32 == WM_RBUTTONUP => {
            let menu = CreatePopupMenu();
            AppendMenuW(menu, MF_STRING, MENU_OPEN, wide(t("Yanyana'yı aç", "Open Yanyana")).as_ptr());
            AppendMenuW(menu, MF_STRING, MENU_EXIT, wide(t("Yanyana'yı kapat", "Quit Yanyana")).as_ptr());
            let p = cursor().unwrap_or((0, 0));
            SetForegroundWindow(h);
            let c = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, p.0, p.1, 0, h, null());
            DestroyMenu(menu);
            match c as usize {
                MENU_EXIT => {
                    DestroyWindow(h);
                }
                MENU_OPEN => {
                    with_app(|a| a.panel.toggle());
                }
                _ => {}
            }
            0
        }
        WM_DESTROY => {
            with_app(|a| {
                let acts = a.engine.force_local();
                a.apply(acts);
                let acts = a.engine.set_connected(false);
                a.apply(acts);
                a.show_cursor(true);
                a.tray(NIM_DELETE);
                a.video.shutdown();
            });
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(h, m, w, l),
    }
}

pub fn run(cfg: Config) -> Result<(), String> {
    unsafe {
        CreateMutexW(null(), 0, wide("Local\\YanyanaTekKopya").as_ptr());
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return Err(t("Yanyana zaten çalışıyor.", "Yanyana is already running.").into());
        }
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS);
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);

        let inst = GetModuleHandleW(null());
        let class = wide("YanyanaPencere");
        let mut wc: WNDCLASSW = zeroed();
        wc.lpfnWndProc = Some(wnd_proc);
        wc.hInstance = inst;
        wc.lpszClassName = class.as_ptr();
        wc.hbrBackground = GetStockObject(BLACK_BRUSH);
        RegisterClassW(&wc);
        let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED;
        let hwnd = CreateWindowExW(
            ex, class.as_ptr(), wide("Yanyana").as_ptr(), WS_POPUP, 0, 0, 16, 16, null_mut(), null_mut(), inst, null(),
        );
        if hwnd.is_null() {
            return Err(t("pencere açılamadı", "could not open the window").into());
        }
        // Neredeyse görünmez: yalnızca altındaki imleci gizler.
        SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA);

        let (tx, events) = channel();
        let tx = Mutex::new(tx);
        let target = hwnd as isize;
        let clip = clip::start();
        if clip.is_none() {
            log(t("pano başlatılamadı", "could not start the clipboard"));
        }
        let (inbox, clip_net) = clip.unzip();
        let clip_files = inbox.clone();
        let net = Net::new(cfg.key, Arc::new(|s: String| log(&s)), Arc::new(move |e| {
            let e = match e {
                Event::Clip(s) => {
                    if let Some(i) = &inbox {
                        i.put(clip::Item::Text(s));
                    }
                    return;
                }
                e => e,
            };
            let _ = tx.lock().unwrap().send(e);
            PostMessageW(target as HWND, WM_NET, 0, 0);
        }));

        restore_leftover();
        crate::gpu::warm_up();
        audio::start();
        for (id, vk) in [(KEY_LEFT, VK_LEFT), (KEY_RIGHT, VK_RIGHT)] {
            if RegisterHotKey(hwnd, id, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, vk as u32) == 0 {
                log(t("Ctrl+Alt+Ok kısayolu alınamadı (başka bir program kullanıyor)", "could not register the Ctrl+Alt+Arrow shortcut (another program uses it)"));
            }
        }
        anim::RIGHT.store(cfg.side == Side::Right, std::sync::atomic::Ordering::Relaxed);
        MagInitialize();

        let handle = panel::Handle::new();
        let on_link = handle.clone();
        let hub = Hub::new(panel::roots(), net.active_flag(), Box::new(move |up| on_link.link(up)));
        if let Some(i) = clip_files {
            hub.set_clip(Box::new(move |v| i.put(clip::Item::Files(v))));
        }
        if let Some(c) = clip_net {
            let _ = c.send((net.clone(), hub.clone()));
        }
        let files = hub.clone();
        net.set_files(Arc::new(move |s, t| files.run(s, t)));
        let video = Video::new();
        video.set_main(hwnd as isize);
        panel::run(hub, video.clone(), handle.clone(), cfg.side, cfg.first);
        let v = video.clone();
        net.set_video(Arc::new(move |s, t| v.run(s, t)));

        let mut engine = Engine::new(cfg.side, screen());
        engine.dragging = Box::new(|| dragged().is_some());
        let small = GetSystemMetrics(SM_CXSMICON).max(16);
        let mut app = App {
            engine,
            net: net.clone(),
            events,
            session: None,
            hwnd,
            hooks: [null_mut(); 2],
            hooked_at: Instant::now(),
            inject_warned: None,
            placed: None,
            wifi: None,
            panel: handle.clone(),
            video: video.clone(),
            follow: None,
            cursor_off: false,
            side: cfg.side,
            pressing: None,
            pushed: 0,
            icons: [make_icon(small, false), make_icon(small, true)],
            test: cfg.test,
        };
        if !app.hook() {
            return Err(t("fare ve klavye dinlenemedi", "could not listen to the mouse and keyboard").into());
        }
        app.tray(NIM_ADD);
        APP.with(|a| *a.borrow_mut() = Some(app));

        log(t("başladı", "started"));
        match cfg.peer {
            Some(p) => net.run_client(format!("{p}:{}", cfg.port), |s| log(&s)),
            None => {
                let l = TcpListener::bind(("0.0.0.0", cfg.port)).map_err(|e| tf!("port açılamadı: {e}", "could not open the port: {e}"))?;
                net.run_server(l, |s| log(&s));
            }
        }

        SetTimer(hwnd, 1, TICK_MS, None);
        let mut m: MSG = zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        log(t("kapandı", "stopped"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::norm;

    #[test]
    fn every_pixel_maps_back_to_itself() {
        for len in [1080, 1366, 1440, 1920, 2560, 3840, 4480] {
            for start in [0, -1920] {
                for v in start..start + len {
                    assert_eq!((norm(v, start, len) as i64 * len as i64 / 65536) as i32 + start, v);
                }
            }
        }
    }
}
