//! İlk açılış: iki PC'yi bir kodla eşleştirir ve ayar dosyasını yazar.
//!
//! Kod 100 bitlik rastgele bir sayıdır ve ağdan hiç geçmez: bir PC'de görünür, öbürüne elle
//! yazılır. Bağlantının anahtarı ondan türetilir, bu yüzden tahmin ederek bulunamaz.

use crate::engine::Side;
use crate::lang::t;
use crate::look::*;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::mem::zeroed;
use std::path::Path;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
use windows_sys::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem, GetDpiForWindow};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Birbirine karışan harfler (I, L, O, U) yoktur.
const LETTERS: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE_LEN: usize = 20;
const WIDTH: f32 = 600.0;
const HEIGHT: f32 = 470.0;

fn new_code() -> Result<String, String> {
    let mut b = [0u8; CODE_LEN];
    let r = unsafe { BCryptGenRandom(null_mut(), b.as_mut_ptr(), b.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if r != 0 {
        return Err(t("rastgele sayı üretilemedi", "could not generate random numbers").into());
    }
    Ok(b.iter().map(|b| LETTERS[(b & 31) as usize] as char).collect())
}

/// Yazılanı kodun harflerine çevirir; boşluk ve çizgileri atar, benzer harfleri düzeltir.
fn clean(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c.to_ascii_uppercase() {
            'O' => Some('0'),
            'I' | 'L' | 'ı' | 'İ' => Some('1'),
            c if c.is_ascii() && LETTERS.contains(&(c as u8)) => Some(c),
            _ => None,
        })
        .take(CODE_LEN)
        .collect()
}

fn grouped(code: &str) -> String {
    let v: Vec<char> = code.chars().collect();
    v.chunks(4).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join("-")
}

fn ini(code: &str, peer: Option<&str>, side: Side) -> String {
    let key: String = Sha256::digest(format!("yanyana-1:{code}")).iter().map(|b| format!("{b:02x}")).collect();
    let side = if side == Side::Left { "left" } else { "right" };
    let mut s = format!("key={key}\r\nside={side}\r\n");
    if let Some(p) = peer {
        s += &format!("peer={p}\r\n");
    }
    s
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Choose,
    /// Kod bu PC'de gösterilir; bağlantıyı bu PC bekler.
    Show,
    /// Kod buraya yazılır.
    Enter,
}

#[derive(Clone, Copy, PartialEq)]
enum Act {
    Side(Side),
    Go(Step),
    Field(usize),
    Save,
}

struct Setup {
    hwnd: HWND,
    canvas: Option<Canvas>,
    hits: Vec<(R, Act)>,
    hot: Option<Act>,
    step: Step,
    side: Side,
    code: String,
    /// Öbür PC'nin adı ve kodu.
    fields: [String; 2],
    focus: usize,
    error: String,
    file: std::path::PathBuf,
    saved: bool,
}

thread_local! {
    static SETUP: RefCell<Option<Setup>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Setup) -> R) -> Option<R> {
    SETUP.with(|p| p.try_borrow_mut().ok().and_then(|mut p| p.as_mut().map(f)))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn clipboard() -> String {
    unsafe {
        if OpenClipboard(null_mut()) == 0 {
            return String::new();
        }
        let h = GetClipboardData(13); // CF_UNICODETEXT
        let p = if h.is_null() { null_mut() } else { GlobalLock(h) as *mut u16 };
        let mut s = String::new();
        if !p.is_null() {
            let v = std::slice::from_raw_parts(p, (GlobalSize(h) / 2).min(500));
            s = String::from_utf16_lossy(v.split(|c| *c == 0).next().unwrap_or(&[]));
            GlobalUnlock(h);
        }
        CloseClipboard();
        s
    }
}

impl Setup {
    fn button(&mut self, c: &Canvas, b: R, s: &str, a: Act, main: bool) {
        let hot = self.hot == Some(a);
        let (back, ink) = match (main, hot) {
            (true, h) => (if h { mix(ACCENT, 0x8fe3c6, 0.6) } else { ACCENT }, 0x06241c),
            (_, h) => (if h { HOVER } else { CARD }, TEXT),
        };
        c.fill(b, 8.0, back);
        if !main {
            c.stroke(b, 8.0, LINE, 1.0);
        }
        c.text(s, b, Font::Bold, ink, Align::Center);
        self.hits.push((b, a));
    }

    fn field(&mut self, c: &Canvas, b: R, i: usize, label: &str, hint: &str) {
        c.text(label, r(b.x, b.y - 26.0, b.w, 22.0), Font::Small, DIM, Align::Left);
        let on = self.focus == i;
        c.fill(b, 8.0, CARD);
        c.stroke(b, 8.0, if on { ACCENT } else { LINE }, if on { 1.5 } else { 1.0 });
        let s = if i == 1 { grouped(&self.fields[1]) } else { self.fields[0].clone() };
        let q = r(b.x + 14.0, b.y, b.w - 28.0, b.h);
        if s.is_empty() && !on {
            c.text(hint, q, Font::Body, 0x566176, Align::Left);
        } else {
            c.text(&if on { format!("{s}|") } else { s }, q, Font::Body, TEXT, Align::Left);
        }
        self.hits.push((b, Act::Field(i)));
    }

    fn draw(&mut self, c: &Canvas) {
        let (x, w) = (40.0, WIDTH - 80.0);
        c.fill(r(0.0, 0.0, WIDTH, HEIGHT), 0.0, BG);
        c.text("Yanyana", r(x, 26.0, w, 36.0), Font::Title, TEXT, Align::Left);
        let half = (w - 14.0) / 2.0;
        match self.step {
            Step::Choose => {
                let s = t("İki bilgisayarı tek masaüstü gibi kullanın.", "Use two PCs like one desktop.");
                c.text(s, r(x, 62.0, w, 24.0), Font::Body, DIM, Align::Left);
                let s = t("1. Öbür bilgisayar bunun hangi yanında duruyor?", "1. Which side of this PC is the other one on?");
                c.text(s, r(x, 112.0, w, 24.0), Font::Bold, TEXT, Align::Left);
                for (i, (side, s)) in
                    [(Side::Left, t("Solunda", "Left")), (Side::Right, t("Sağında", "Right"))].into_iter().enumerate()
                {
                    let b = r(x + i as f32 * (half + 14.0), 146.0, half, 46.0);
                    self.button(c, b, s, Act::Side(side), self.side == side);
                }
                let s = t("2. Bilgisayarları eşleştirin", "2. Pair the two PCs");
                c.text(s, r(x, 226.0, w, 24.0), Font::Bold, TEXT, Align::Left);
                let s = t("Kod göster (önce bu PC)", "Show a code (start here)");
                self.button(c, r(x, 260.0, half, 46.0), s, Act::Go(Step::Show), false);
                let s = t("Kodu gir (ikinci PC)", "Enter a code (second PC)");
                self.button(c, r(x + half + 14.0, 260.0, half, 46.0), s, Act::Go(Step::Enter), false);
                let s = t(
                    "Yanyana'yı iki bilgisayarda da açın. Birinde kodu gösterin, öbürüne o kodu yazın.",
                    "Open Yanyana on both PCs. Show the code on one and type it on the other.",
                );
                c.text(s, r(x, 326.0, w, 22.0), Font::Small, DIM, Align::Left);
            }
            Step::Show => {
                let s = t("Bunları öbür bilgisayara yazın:", "Type these on the other PC:");
                c.text(s, r(x, 72.0, w, 24.0), Font::Body, DIM, Align::Left);
                let name = std::env::var("COMPUTERNAME").unwrap_or_default();
                let rows = [(t("Bu PC'nin adı", "This PC's name"), name), (t("Kod", "Code"), grouped(&self.code))];
                for (i, (a, v)) in rows.into_iter().enumerate() {
                    let b = r(x, 116.0 + i as f32 * 92.0, w, 78.0);
                    c.card(b);
                    c.text(a, r(b.x + 18.0, b.y + 10.0, w - 36.0, 20.0), Font::Small, DIM, Align::Left);
                    c.text(&v, r(b.x + 18.0, b.y + 32.0, w - 36.0, 36.0), Font::Title, SOFT, Align::Left);
                }
                let s = t(
                    "Kodu yazdıktan sonra Bitir'e basın. Windows sorarsa özel ağda izin verin.",
                    "Press Done once the code is typed there. If Windows asks, allow private networks.",
                );
                c.text(s, r(x, 310.0, w, 22.0), Font::Small, DIM, Align::Left);
            }
            Step::Enter => {
                let s = t("Öbür bilgisayarda görünenleri yazın:", "Type what the other PC shows:");
                c.text(s, r(x, 72.0, w, 24.0), Font::Body, DIM, Align::Left);
                self.field(c, r(x, 140.0, w, 46.0), 0, t("Öbür PC'nin adı", "The other PC's name"), "DESKTOP-ABC123");
                self.field(c, r(x, 230.0, w, 46.0), 1, t("Kod", "Code"), "0000-0000-0000-0000-0000");
            }
        }
        if !self.error.is_empty() {
            c.text(&self.error, r(x, 346.0, w, 24.0), Font::Small, WARN, Align::Left);
        }
        if self.step != Step::Choose {
            let y = HEIGHT - 80.0;
            self.button(c, r(x, y, 120.0, 44.0), t("Geri", "Back"), Act::Go(Step::Choose), false);
            let s = if self.step == Step::Show { t("Bitir", "Done") } else { t("Bağlan", "Connect") };
            self.button(c, r(x + w - 160.0, y, 160.0, 44.0), s, Act::Save, true);
        }
    }

    fn paint(&mut self) {
        let mut q: RECT = unsafe { zeroed() };
        unsafe { GetClientRect(self.hwnd, &mut q) };
        let dpi = unsafe { GetDpiForWindow(self.hwnd) }.max(96) as f32;
        let c = match self.canvas.take() {
            Some(c) => c,
            None => match Canvas::new(self.hwnd as isize, q.right as u32, q.bottom as u32, dpi) {
                Ok(c) => c,
                Err(e) => return crate::log(&tf!("çizim: {}", "drawing: {}", e.message())),
            },
        };
        self.hits.clear();
        unsafe { c.rt.BeginDraw() };
        self.draw(&c);
        if unsafe { c.rt.EndDraw(None, None) }.is_ok() {
            self.canvas = Some(c);
        }
    }

    fn at(&self, l: LPARAM) -> Option<Act> {
        let k = 96.0 / unsafe { GetDpiForWindow(self.hwnd) }.max(96) as f32;
        let (x, y) = ((l & 0xffff) as i16 as f32 * k, (l >> 16 & 0xffff) as i16 as f32 * k);
        self.hits.iter().rev().find(|h| h.0.has(x, y)).map(|h| h.1)
    }

    fn put(&mut self, s: &str) {
        let f = &mut self.fields[self.focus];
        if self.focus == 1 {
            *f = clean(&format!("{f}{s}"));
        } else {
            f.extend(s.chars().filter(|c| c.is_alphanumeric() || "-._".contains(*c)));
            *f = f.chars().take(63).collect();
        }
    }

    fn act(&mut self, a: Act) {
        self.error.clear();
        match a {
            Act::Side(s) => self.side = s,
            Act::Field(i) => self.focus = i,
            Act::Go(s) => {
                self.step = s;
                self.focus = 0;
            }
            Act::Save => self.save(),
        }
    }

    fn save(&mut self) {
        let text = if self.step == Step::Show {
            ini(&self.code, None, self.side)
        } else {
            if self.fields[0].is_empty() {
                self.error = t("Öbür PC'nin adını yazın", "Type the other PC's name").into();
                return;
            }
            if self.fields[1].len() != CODE_LEN {
                self.error = t("Kod 20 harf ve rakamdan oluşur", "The code has 20 letters and digits").into();
                return;
            }
            ini(&self.fields[1], Some(&self.fields[0]), self.side)
        };
        match std::fs::write(&self.file, text) {
            Ok(()) => self.saved = true,
            Err(e) => self.error = tf!("Ayarlar kaydedilemedi: {e}", "Could not save the settings: {e}"),
        }
    }
}

unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let act = |a: Option<Act>| {
        let done = with(|s| {
            if let Some(a) = a {
                s.act(a);
            }
            s.saved
        });
        if done == Some(true) {
            DestroyWindow(h);
        } else {
            InvalidateRect(h, null(), 0);
        }
    };
    match m {
        WM_PAINT => {
            with(|s| s.paint());
            ValidateRect(h, null());
        }
        WM_ERASEBKGND => return 1,
        WM_SIZE => {
            with(|s| s.canvas = None);
        }
        WM_DPICHANGED => {
            let q = &*(l as *const RECT);
            let f = SWP_NOZORDER | SWP_NOACTIVATE;
            SetWindowPos(h, null_mut(), q.left, q.top, q.right - q.left, q.bottom - q.top, f);
        }
        WM_MOUSEMOVE => {
            let changed = with(|s| {
                let a = s.at(l);
                std::mem::replace(&mut s.hot, a) != a
            });
            if changed == Some(true) {
                InvalidateRect(h, null(), 0);
            }
        }
        WM_LBUTTONDOWN => act(with(|s| s.at(l)).flatten()),
        WM_CHAR => {
            let enter = with(|s| s.step == Step::Enter).unwrap_or(false);
            if enter && w == 13 {
                act(Some(Act::Save));
            } else if enter {
                // Pano kilit dışında okunur.
                let pasted = if w == 22 { clipboard() } else { String::new() };
                with(|s| match w {
                    8 => {
                        s.fields[s.focus].pop();
                    }
                    9 => s.focus ^= 1,
                    22 => s.put(&pasted),
                    _ => {
                        if let Some(c) = char::from_u32(w as u32).filter(|c| !c.is_control()) {
                            s.put(&c.to_string());
                        }
                    }
                });
                act(None);
            }
        }
        WM_DESTROY => PostQuitMessage(0),
        _ => return DefWindowProcW(h, m, w, l),
    }
    0
}

/// Eşleştirme penceresini gösterir. Vazgeçilirse `false`.
pub fn run(file: &Path) -> Result<bool, String> {
    let code = new_code()?;
    unsafe {
        let inst = GetModuleHandleW(null());
        let class = wide("YanyanaKurulum");
        let mut c: WNDCLASSW = zeroed();
        c.lpfnWndProc = Some(proc);
        c.hInstance = inst;
        c.lpszClassName = class.as_ptr();
        c.hIcon = make_icon(32, true);
        c.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        RegisterClassW(&c);
        let (style, dpi) = (WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX, GetDpiForSystem().max(96));
        let k = dpi as f32 / 96.0;
        let mut q = RECT { left: 0, top: 0, right: (WIDTH * k) as i32, bottom: (HEIGHT * k) as i32 };
        AdjustWindowRectExForDpi(&mut q, style, 0, 0, dpi);
        let (w, h) = (q.right - q.left, q.bottom - q.top);
        let (x, y) = ((GetSystemMetrics(SM_CXSCREEN) - w) / 2, (GetSystemMetrics(SM_CYSCREEN) - h) / 2);
        let hwnd = CreateWindowExW(
            0, class.as_ptr(), wide("Yanyana").as_ptr(), style, x, y, w, h, null_mut(), null_mut(), inst, null(),
        );
        if hwnd.is_null() {
            return Err(t("pencere açılamadı", "could not open the window").into());
        }
        for (id, v) in [(20u32, 1u32), (35, gdi(BG))] {
            DwmSetWindowAttribute(hwnd, id, &v as *const u32 as *const _, 4);
        }
        let s = Setup {
            hwnd,
            canvas: None,
            hits: vec![],
            hot: None,
            step: Step::Choose,
            side: Side::Right,
            code,
            fields: Default::default(),
            focus: 0,
            error: String::new(),
            file: file.into(),
            saved: false,
        };
        SETUP.with(|x| *x.borrow_mut() = Some(s));
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        let mut m: MSG = zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
    Ok(SETUP.with(|x| x.borrow_mut().take()).is_some_and(|s| s.saved))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_code_gives_the_same_key_on_both_pcs() {
        let code = new_code().unwrap();
        assert_eq!(code.len(), CODE_LEN);
        assert_ne!(code, new_code().unwrap());
        // Küçük harf, boşluk ve çizgi fark etmez.
        let typed = clean(&format!(" {} ", grouped(&code).to_lowercase()));
        assert_eq!(typed, code);
        let a = crate::parse(&ini(&code, None, Side::Right)).unwrap();
        let b = crate::parse(&ini(&typed, Some("PC-1"), Side::Left)).unwrap();
        assert_eq!(a.key, b.key);
        assert_eq!((a.peer, b.peer.as_deref()), (None, Some("PC-1")));
        assert_eq!((a.side, b.side), (Side::Right, Side::Left));
        assert_ne!(a.key, crate::parse(&ini(&new_code().unwrap(), None, Side::Left)).unwrap().key);
        assert_eq!(clean("oOiIlLıİ"), "00111111");
    }
}
