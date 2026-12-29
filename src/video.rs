//! Bir pencereyi öbür PC'nin ekranına taşır: canlı görüntüsü orada durur, fare ve
//! klavye oradan buraya gelir. Program hep kendi PC'sinde çalışır.
//!
//! Kendi bağlantısını kullanır. Aynı anda en çok iki kare yoldadır: ağ yavaşlarsa
//! kareler birikmez, atlanır; böylece görüntü geride kalmaz ve fare beklemez.

use crate::lang::t;
use crate::anim::{self, Cmd};
use crate::audio;
use crate::gpu::{clock, init_thread, Capture, Encoder, Frame, Gpu};
use crate::log;
use crate::net::{send_loop, MsgReader};
use crate::viewer::{self, View, Viewer};
use crate::wire::{enough, spares, Assembler, Meta, Need, Rate, Sent, Wire, RATE_START};
use snow::StatelessTransportState;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::DwmGetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const PING: u8 = 0;
const OPEN: u8 = 1;
const FRAME: u8 = 2;
pub const ACK: u8 = 3;
/// Kaynak pencere kapandı veya gösterim bitti.
const CLOSE: u8 = 4;
/// Gösteren taraf pencereyi geri yolluyor: tutulan yer ve imleci izlesin mi.
const RETURN: u8 = 5;
const ECHO: u8 = 6;
const ECHO_BACK: u8 = 7;
/// Taşıyan fare düğmesi bırakıldı.
const DROP: u8 = 8;
/// Gösteren taraftaki fare ve klavye.
pub const INPUT: u8 = 9;
/// Basılan yer başlık çubuğu (2) veya küçültme düğmesi (8): işi gösteren taraf yapar.
const HIT: u8 = 10;
const DELAY: u8 = 11;
const CURSOR: u8 = 12;
/// Sıra numaralı mesaj; hızlı kanaldan da gelmiş olabilir.
const SEQ: u8 = 13;
const UDP_PORT: u8 = 14;
/// Kare tamamlanamadı, baştan başla.
const KEY_FRAME: u8 = 15;
/// Karşının ölçtüğü paket kaybı (binde).
const LOSS: u8 = 16;
/// Hızlı kanal çalışmıyorken ses.
const SOUND: u8 = 17;
/// Pencere boyutlanabilir mi, büyütülmüş mü, en küçük ve en büyük boyutu.
const LIMITS: u8 = 18;

/// Aynı anda öbür PC'ye verilebilecek pencere (ekran kartının sıkıştırıcı sayısı sınırlıdır).
const MAX_GIVEN: usize = 6;

/// Yalnızca hızlı kanalda kullanılan türler.
const W_SHARD: u8 = 1;
const W_AGAIN: u8 = 2;
const W_QUICK: u8 = 3;
const W_SOUND: u8 = 4;

pub const IN_AT: u8 = 0;
pub const IN_BUTTON: u8 = 1;
pub const IN_WHEEL: u8 = 2;
pub const IN_KEY: u8 = 3;
/// İmleç gösterilen pencerenin üzerinde mi.
pub const IN_OVER: u8 = 4;
pub const IN_FOCUS: u8 = 5;
/// Gösterilen pencere boyutlandırıldı (genişlik, yükseklik).
pub const IN_SIZE: u8 = 6;
/// Büyüt veya eski boyutuna getir.
pub const IN_MAX: u8 = 7;

const MAX_IN_FLIGHT: u32 = 2;
/// Hareket durunca yazılar netleşsin diye son kare birkaç kez daha gönderilir.
const REFINE: u32 = 4;
const REFINE_EVERY: Duration = Duration::from_millis(60);
const REPORT_EVERY: Duration = Duration::from_secs(10);

/// Ana iş parçacığına yapılacaklar geldi.
pub const WM_CTL: u32 = WM_APP + 4;

/// Fareyi ve klavyeyi yalnızca ana iş parçacığı oynatır.
pub enum Ctl {
    At { x: i32, y: i32 },
    Button { btn: u8, down: bool },
    Wheel { delta: i16, horizontal: bool },
    Key { vk: u16, scan: u16, ext: bool, down: bool },
    /// Gösterilen pencereyle iş bitti.
    Away,
    /// Geri gelen pencere imleci izlesin.
    Follow { hwnd: isize, gx: f32, gy: f32 },
    Drop,
}

enum Source {
    /// `when`: onayın ulaştığı an.
    Ack { id: u32, view_us: u32, when: i64 },
    KeyFrame,
    Rtt(i64),
    Stop,
}

/// Son sıra numarası ve hızlı kanalda tekrarlanan son mesajlar.
type Numbered = (u32, VecDeque<Vec<u8>>);

#[derive(Clone)]
pub struct Peer {
    out: Sender<Vec<u8>>,
    wire: Arc<Wire>,
    quick: Arc<Mutex<Numbered>>,
}

impl Peer {
    /// Hiç beklemez. Küçük mesajlar iki yoldan birden gider ve ilk gelen uygulanır;
    /// hızlı kanalda son birkaçı tekrarlandığı için tek kayıp gecikme yapmaz.
    pub fn send(&self, kind: u8, parts: &[&[u8]]) -> bool {
        let mut q = self.quick.lock().unwrap();
        q.0 += 1;
        let mut m = q.0.to_le_bytes().to_vec();
        m.push(kind);
        parts.iter().for_each(|p| m.extend(*p));
        if m.len() < 400 {
            q.1.push_back(m.clone());
            while q.1.len() > 6 || q.1.iter().map(|m| m.len() + 2).sum::<usize>() > 1100 {
                q.1.pop_front();
            }
            let mut d = vec![];
            for m in &q.1 {
                d.extend((m.len() as u16).to_le_bytes());
                d.extend(m);
            }
            self.wire.send(W_QUICK, &[&d]);
        }
        self.out.send([&[SEQ], &m[..]].concat()).is_ok()
    }

    /// Sıra numarasız, yalnızca asıl bağlantıdan.
    fn raw(&self, kind: u8, parts: &[&[u8]]) -> bool {
        let mut m = vec![kind];
        parts.iter().for_each(|p| m.extend(*p));
        self.out.send(m).is_ok()
    }
}

/// Tek bir gösterimin hattı: her mesajın başında gösterimin numarası gider.
#[derive(Clone)]
pub struct Line {
    peer: Peer,
    no: u8,
}

impl Line {
    fn with<R>(&self, parts: &[&[u8]], f: impl FnOnce(&[&[u8]]) -> R) -> R {
        let no = [self.no];
        let mut v: Vec<&[u8]> = vec![&no];
        v.extend(parts);
        f(&v)
    }
    pub fn send(&self, kind: u8, parts: &[&[u8]]) -> bool {
        self.with(parts, |p| self.peer.send(kind, p))
    }
    fn raw(&self, kind: u8, parts: &[&[u8]]) -> bool {
        self.with(parts, |p| self.peer.raw(kind, p))
    }
}

/// Öbür PC'de gösterilen pencere.
struct Giving {
    no: u8,
    hwnd: isize,
    title: String,
    tx: Sender<Source>,
    input: Sender<Vec<u8>>,
    /// İmleçle geri taşınıyor; animasyonu zaten başladı.
    returning: bool,
    ms: Arc<AtomicU32>,
}

/// Öbür PC'nin burada gösterilen penceresi.
struct Show {
    no: u8,
    viewer: Viewer,
    parts: Assembler,
    /// İlk ses gelince açılır.
    player: Option<audio::Player>,
    ms: u32,
}

/// Canlı bir pencerenin özeti.
pub struct Live {
    pub no: u8,
    /// Bu PC'nin penceresi öbür PC'de mi (yoksa tersi mi)?
    pub given: bool,
    pub title: String,
    pub ms: u32,
}

/// Ana iş parçacığına gidecekler ve fareyi şu an kullanan gösterim.
#[derive(Default)]
struct Queue {
    list: VecDeque<Ctl>,
    over: Option<u8>,
}

#[derive(Default)]
pub struct Video {
    peer: Mutex<Option<Peer>>,
    giving: Mutex<Vec<Giving>>,
    /// Kenara bastırılan pencere için önceden açılan sıkıştırıcı.
    ready: Mutex<Option<(isize, Sender<Go>, Instant)>>,
    shows: Mutex<Vec<Show>>,
    ctl: Mutex<Queue>,
    main: AtomicIsize,
    /// Bir pencere fareyle taşınıyor; düğme bırakılınca öbür PC'ye haber verilir.
    carrying: AtomicBool,
    /// Sıradaki gösterimin numarası ve gönderilen son kareler.
    stream: AtomicU32,
    sent: Sent,
    /// Karşının bildirdiği paket kaybı (binde).
    loss: AtomicU32,
    /// Öbür PC'de gösterilen kare sayısı.
    shown: AtomicU64,
}
fn u32_at(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?))
}

fn u16_at(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?))
}

pub fn frac(v: f32) -> [u8; 2] {
    ((v.clamp(0.0, 1.0) * 65535.0).round() as u16).to_le_bytes()
}

fn frac_at(b: &[u8], i: usize) -> Option<f32> {
    Some(u16_at(b, i)? as f32 / 65535.0)
}

/// Pencerenin görünen sınırları; yakalanan görüntüyle aynı alandır.
pub fn bounds(h: isize) -> RECT {
    let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    unsafe {
        if DwmGetWindowAttribute(h as HWND, 9, &mut r as *mut _ as *mut _, 16) != 0 {
            GetWindowRect(h as HWND, &mut r);
        }
    }
    r
}

impl Video {
    pub fn new() -> Arc<Video> {
        Default::default()
    }

    pub fn set_main(&self, h: isize) {
        self.main.store(h, Ordering::SeqCst);
    }

    /// Canlı pencereler: önce buradan gidenler, sonra gelenler.
    pub fn status(&self) -> Vec<Live> {
        let mut v: Vec<Live> = vec![];
        for g in &*self.giving.lock().unwrap() {
            v.push(Live { no: g.no, given: true, title: g.title.clone(), ms: g.ms.load(Ordering::Relaxed) });
        }
        for s in &*self.shows.lock().unwrap() {
            v.push(Live { no: s.no, given: false, title: s.viewer.title.clone(), ms: s.ms });
        }
        v
    }

    fn wake(&self) {
        unsafe { PostMessageW(self.main.load(Ordering::SeqCst) as HWND, WM_CTL, 0, 0) };
    }

    fn push(&self, c: Ctl) {
        let mut q = self.ctl.lock().unwrap();
        if let (Ctl::At { .. }, Some(Ctl::At { .. })) = (&c, q.list.back()) {
            q.list.pop_back(); // yalnızca en yeni yer önemli
        }
        q.list.push_back(c);
        drop(q);
        self.wake();
    }

    /// Fare bir gösterime girdi veya çıktı. Bir pencereden ötekine geçerken eskisinin çıkışı
    /// geç işlenirse yenisinin tıklamasını bozmasın diye yalnızca sonuncunun çıkışı sayılır.
    fn over(&self, no: u8, on: bool) {
        let mut q = self.ctl.lock().unwrap();
        if on {
            q.over = Some(no);
        } else if q.over == Some(no) {
            q.over = None;
            q.list.push_back(Ctl::Away);
            drop(q);
            self.wake();
        }
    }
    pub fn next_ctl(&self) -> Option<Ctl> {
        self.ctl.lock().unwrap().list.pop_front()
    }

    /// Pencere kenara bastırılıyor: geçerse beklenmesin diye sıkıştırıcı şimdiden açılır.
    pub fn prepare(self: &Arc<Self>, hwnd: isize) {
        let mine = self.shows.lock().unwrap().iter().any(|s| s.viewer.hwnd() == hwnd);
        let mut r = self.ready.lock().unwrap();
        if mine || r.as_ref().is_some_and(|r| r.0 == hwnd && r.2.elapsed() < Duration::from_secs(5)) {
            return;
        }
        *r = Some((hwnd, self.worker(hwnd), Instant::now()));
    }

    fn worker(self: &Arc<Self>, hwnd: isize) -> Sender<Go> {
        let (tx, rx) = channel::<Go>();
        let me = self.clone();
        thread::spawn(move || {
            init_thread();
            let ready = Ready::new(hwnd);
            if let Ok(go) = rx.recv_timeout(Duration::from_secs(10)) {
                me.run_give(hwnd, go, ready);
            }
        });
        tx
    }

    /// Bu PC'deki pencereyi öbür PC'ye verir. `grab`: farenin pencerede tuttuğu yer.
    pub fn give(self: &Arc<Self>, hwnd: isize, grab: Option<(f32, f32)>) {
        if is_proxy(hwnd) {
            return;
        }
        let refuse = |why: &str| {
            anim::send(Cmd::Arrive { hwnd, grab: None });
            log(&tf!("pencere gönderilemedi: {why}", "could not send the window: {why}"));
        };
        let Some(peer) = self.peer.lock().unwrap().clone() else { return refuse(t("öbür PC bağlı değil", "the other PC is not connected")) };
        let (tx, rx) = channel();
        let (input, keys) = channel();
        let title = title(hwnd as HWND);
        let ms = Arc::new(AtomicU32::new(0));
        let no = {
            let mut g = self.giving.lock().unwrap();
            if g.iter().any(|g| g.hwnd == hwnd) {
                return;
            }
            if g.len() >= MAX_GIVEN {
                drop(g);
                return refuse(t("aynı anda en çok 6 pencere gidebilir", "at most 6 windows can be sent at once"));
            }
            let no = loop {
                let n = self.stream.fetch_add(1, Ordering::SeqCst) as u8;
                if !g.iter().any(|g| g.no == n) {
                    break n;
                }
            };
            g.push(Giving { no, hwnd, title: title.clone(), tx, input, returning: false, ms: ms.clone() });
            no
        };
        let line = Line { peer, no };
        let b = bounds(hwnd);
        let size = [(b.right - b.left).max(2) as u32 & !1, (b.bottom - b.top).max(2) as u32 & !1];
        let (gx, gy) = grab.unwrap_or_default();
        self.carrying.store(grab.is_some(), Ordering::SeqCst);
        let (w, h) = (size[0].to_le_bytes(), size[1].to_le_bytes());
        line.send(OPEN, &[&w, &h, &[grab.is_some() as u8], &frac(gx), &frac(gy), title.as_bytes()]);
        let mut go = Go { line, rx, keys, ms };
        let ready = self.ready.lock().unwrap().take();
        if let Some((_, tx, _)) = ready.filter(|r| r.0 == hwnd && r.2.elapsed() < Duration::from_secs(8)) {
            match tx.send(go) {
                Ok(()) => return,
                Err(e) => go = e.0,
            }
        }
        let _ = self.worker(hwnd).send(go);
    }

    fn run_give(self: &Arc<Self>, hwnd: isize, go: Go, ready: Result<Ready, String>) {
        let Go { line, rx, keys, ms } = go;
        let state = Arc::new(Hold { over: AtomicBool::new(false) });
        let (v, l, s) = (self.clone(), line.clone(), state.clone());
        let hands = thread::spawn(move || control(&v, hwnd, &l, &keys, &s));
        // Beklenmedik bir hata pencereyi gizli bırakmasın: aşağıdaki toparlama her durumda çalışır.
        let run = || ready.and_then(|r| stream(self, hwnd, &line, &rx, &state, r, &ms));
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
        if let Err(e) = r.unwrap_or_else(|_| Err(t("beklenmedik hata", "unexpected error").into())) {
            log(&tf!("görüntü gönderilemedi: {e}", "could not send the picture: {e}"));
        }
        let returning = {
            let mut g = self.giving.lock().unwrap();
            let i = g.iter().position(|g| g.no == line.no);
            i.is_some_and(|i| g.remove(i).returning)
        };
        line.send(CLOSE, &[]);
        self.sent.forget(line.no);
        drop(rx);
        // İmleçle geri geliyorsa animasyonu zaten başladı.
        if !returning && is_veiled(hwnd) {
            anim::send(Cmd::Arrive { hwnd, grab: None });
        }
        let _ = hands.join();
    }

    /// Kenardan geçirilen pencere: öbür PC'nin penceresiyse geri döner, değilse gider.
    pub fn carry(self: &Arc<Self>, hwnd: isize, gx: f32, gy: f32) {
        let mine = self.shows.lock().unwrap().iter().find(|s| s.viewer.hwnd() == hwnd && s.viewer.leave()).map(|s| s.no);
        if let Some(no) = mine {
            self.carrying.store(true, Ordering::SeqCst);
            self.line(no, RETURN, &[&[1], &frac(gx), &frac(gy)]);
        } else {
            self.give(hwnd, Some((gx, gy)));
        }
    }

    /// Kısayol: öndeki pencereyi öbür ekrana atar; zaten oranınsa geri yollar.
    pub fn throw(self: &Arc<Self>, hwnd: isize) {
        let theirs = self.shows.lock().unwrap().iter().find(|s| s.viewer.hwnd() == hwnd).map(|s| s.no);
        if let Some(no) = theirs {
            self.send_home(no, false);
        } else if windows_list().iter().any(|w| w.0 == hwnd) {
            self.give(hwnd, None);
        }
    }

    /// Canlı pencereyi kendi PC'sine döndürür.
    pub fn send_home(&self, no: u8, given: bool) {
        if given {
            self.to_source(no, Source::Stop);
        } else {
            self.line(no, RETURN, &[&[0; 5]]);
        }
    }

    /// En son geçen pencereyi, hangi yöndeyse, kendi PC'sine döndürür.
    pub fn bring_back(&self) {
        let v = self.status();
        if let Some(l) = v.iter().rfind(|l| l.given).or(v.last()) {
            self.send_home(l.no, l.given);
        }
    }

    fn send(&self, kind: u8, parts: &[&[u8]]) {
        if let Some(p) = &*self.peer.lock().unwrap() {
            p.send(kind, parts);
        }
    }

    fn line(&self, no: u8, kind: u8, parts: &[&[u8]]) {
        let peer = self.peer.lock().unwrap().clone();
        if let Some(peer) = peer {
            Line { peer, no }.send(kind, parts);
        }
    }

    /// Sol düğme bırakıldı.
    pub fn dropped(&self) {
        if self.carrying.swap(false, Ordering::SeqCst) {
            self.send(DROP, &[]);
        }
        self.drop_viewers();
    }

    fn drop_viewers(&self) {
        self.shows.lock().unwrap().iter().for_each(|s| s.viewer.drop_here());
    }

    fn to_source(&self, no: u8, x: Source) {
        if let Some(g) = self.giving.lock().unwrap().iter().find(|g| g.no == no) {
            let _ = g.tx.send(x);
        }
    }

    fn stop_all(&self) {
        for g in &*self.giving.lock().unwrap() {
            let _ = g.tx.send(Source::Stop);
        }
    }

    fn close(&self, no: u8) {
        let old = {
            let mut s = self.shows.lock().unwrap();
            let i = s.iter().position(|s| s.no == no);
            i.map(|i| s.remove(i))
        };
        drop(old); // kilit dışında kapanır
    }

    fn on_msg(&self, peer: &Peer, m: &[u8]) -> Option<()> {
        match m[0] {
            LOSS => {
                self.loss.store(u32_at(m, 1)?, Ordering::Relaxed);
                return Some(());
            }
            DROP => {
                self.push(Ctl::Drop);
                self.drop_viewers();
                return Some(());
            }
            _ => {}
        }
        let (no, b) = (*m.get(1)?, &m[2..]);
        match m[0] {
            OPEN => {
                let size = (u32_at(b, 0)?, u32_at(b, 4)?);
                let grab = (*b.get(8)? != 0).then_some((frac_at(b, 9)?, frac_at(b, 11)?));
                let title = String::from_utf8_lossy(b.get(13..)?).to_string();
                self.close(no);
                let nth = self.shows.lock().unwrap().len();
                let viewer = Viewer::open(Line { peer: peer.clone(), no }, size, title, grab, nth);
                self.shows.lock().unwrap().push(Show { no, viewer, parts: Assembler::new(no), player: None, ms: 0 });
            }
            CLOSE => self.close(no),
            KEY_FRAME => self.to_source(no, Source::KeyFrame),
            ACK => {
                self.shown.fetch_add(1, Ordering::Relaxed);
                self.to_source(no, Source::Ack { id: u32_at(b, 0)?, view_us: u32_at(b, 4)?, when: clock() })
            }
            RETURN => {
                let follow = *b.first()? != 0;
                let hwnd = {
                    let mut all = self.giving.lock().unwrap();
                    let g = all.iter_mut().find(|g| g.no == no)?;
                    g.returning |= follow;
                    g.hwnd
                };
                if follow {
                    let (gx, gy) = (frac_at(b, 1)?, frac_at(b, 3)?);
                    anim::send(Cmd::Arrive { hwnd, grab: Some((gx, gy)) });
                    self.push(Ctl::Follow { hwnd, gx, gy });
                }
                self.to_source(no, Source::Stop);
            }
            ECHO => {
                Line { peer: peer.clone(), no }.send(ECHO_BACK, &[b]);
            }
            ECHO_BACK => self.to_source(no, Source::Rtt(clock() - i64::from_le_bytes(b.try_into().ok()?))),
            INPUT => {
                if let Some(g) = self.giving.lock().unwrap().iter().find(|g| g.no == no) {
                    let _ = g.input.send(b.to_vec());
                }
            }
            HIT | CURSOR | DELAY | LIMITS => {
                let mut all = self.shows.lock().unwrap();
                let s = all.iter_mut().find(|s| s.no == no)?;
                if m[0] == LIMITS {
                    let two = |i| Some((u16_at(b, i)? as u32, u16_at(b, i + 2)? as u32));
                    s.viewer.limits(*b.first()? as u32, two(1)?, two(5)?);
                    return Some(());
                }
                let n = u32_at(b, 0)?;
                let kind = match m[0] {
                    HIT => viewer::WM_HIT,
                    CURSOR => viewer::WM_SHAPE,
                    _ => {
                        s.ms = n;
                        viewer::WM_DELAY
                    }
                };
                s.viewer.tell(kind, n);
            }
            _ => {}
        }
        Some(())
    }

    /// Asıl bağlantıdan bütün gelen kare: hızlı kanal çalışmıyorken.
    fn whole_frame(&self, b: &[u8]) -> Option<()> {
        let v = View {
            id: u32_at(b, 1)?,
            size: (u32_at(b, 5)?, u32_at(b, 9)?),
            canvas: (u32_at(b, 13)?, u32_at(b, 17)?),
            key: *b.get(21)? != 0,
            data: b[22..].to_vec(),
            got: Instant::now(),
        };
        self.show(b[0], |a| a.whole(b[0], v));
        Some(())
    }

    fn sound(&self, b: &[u8]) {
        let Some(n) = u32_at(b, 1) else { return };
        if let Some(s) = self.shows.lock().unwrap().iter_mut().find(|s| s.no == b[0]) {
            s.player.get_or_insert_with(audio::Player::new).add(n, &b[5..]);
        }
    }

    fn show(&self, no: u8, f: impl FnOnce(&mut Assembler) -> Vec<View>) {
        // Kilit gösterene kadar tutulur: iki kanaldan gelen kareler sırayla gitsin.
        if let Some(s) = self.shows.lock().unwrap().iter_mut().find(|s| s.no == no) {
            for v in f(&mut s.parts) {
                s.viewer.frame(v);
            }
        }
    }

    /// Sıradaki mesajsa uygular; tekrarı veya öncesi eksik olanı atlar.
    fn numbered(&self, next: &Mutex<u32>, peer: &Peer, m: &[u8]) {
        let mut last = next.lock().unwrap();
        if m.len() > 4 && u32_at(m, 0) == Some(*last + 1) {
            *last += 1;
            self.on_msg(peer, &m[4..]);
        }
    }

    fn on_quick(&self, next: &Mutex<u32>, peer: &Peer, kind: u8, b: &[u8]) {
        match kind {
            W_SHARD if !b.is_empty() => self.show(b[0], |a| a.shard(b)),
            W_SOUND => self.sound(b),
            W_AGAIN => self.sent.again(&peer.wire, W_SHARD, b),
            W_QUICK => {
                let mut b = b;
                while let Some(n) = u16_at(b, 0) {
                    let Some(m) = b.get(2..2 + n as usize) else { return };
                    self.numbered(next, peer, m);
                    b = &b[2 + n as usize..];
                }
            }
            _ => {}
        }
    }

    /// Eksik parçaları ister ve kayıp oranını bildirir.
    fn upkeep(&self, peer: &Peer) {
        let (mut before, mut at) = (peer.wire.counts(), Instant::now());
        while peer.wire.alive.load(Ordering::Relaxed) {
            let now = Instant::now();
            let need: Vec<_> = self.shows.lock().unwrap().iter_mut().map(|s| (s.no, s.parts.need(now))).collect();
            for (no, n) in &need {
                match n {
                    Need::Again(m) => peer.wire.send(W_AGAIN, &[m]),
                    Need::Key => {
                        peer.send(KEY_FRAME, &[&[*no]]);
                    }
                    Need::Nothing => {}
                }
            }
            if at.elapsed() > Duration::from_millis(400) {
                let now = peer.wire.counts();
                let (got, all) = (now.0 - before.0, now.1 - before.1);
                if all > 20 {
                    let lost = all.saturating_sub(got) * 1000 / all;
                    peer.send(LOSS, &[&(lost as u32).to_le_bytes()]);
                    before = now;
                }
                at = Instant::now();
            }
            thread::sleep(Duration::from_millis(if need.is_empty() { 50 } else { 2 }));
        }
    }
    /// Bağlantı bitene kadar bekler.
    pub fn run(self: &Arc<Self>, s: TcpStream, t: StatelessTransportState) -> io::Result<()> {
        let t = Arc::new(t);
        let (out, rx) = channel();
        let (ws, wt) = (s.try_clone()?, t.clone());
        thread::spawn(move || send_loop(ws, wt, rx));
        let wire = Wire::new(s.local_addr()?.ip(), t.clone())?;
        let peer = Peer { out, wire: wire.clone(), quick: Default::default() };
        peer.raw(UDP_PORT, &[&wire.port().to_le_bytes()]);
        let next = Arc::new(Mutex::new(0u32));
        let far = s.peer_addr()?.ip();
        let mut reader = MsgReader::new(s.try_clone()?, t);
        let mut first = true;
        let r = loop {
            let m = match reader.next() {
                Ok(m) => m,
                Err(e) => break Err(e),
            };
            if std::mem::take(&mut first) {
                *self.peer.lock().unwrap() = Some(peer.clone());
            }
            match m[0] {
                PING => {}
                SEQ => self.numbered(&next, &peer, &m[1..]),
                FRAME => {
                    self.whole_frame(&m[1..]);
                }
                SOUND => self.sound(&m[1..]),
                UDP_PORT => {
                    let Some(port) = u16_at(&m, 1) else { continue };
                    let (me, p, n) = (self.clone(), peer.clone(), next.clone());
                    wire.open((far, port).into(), move |k, b| me.on_quick(&n, &p, k, b));
                    let (me, p) = (self.clone(), peer.clone());
                    thread::spawn(move || me.upkeep(&p));
                }
                _ => {}
            }
        };
        wire.alive.store(false, Ordering::Relaxed);
        let old = std::mem::take(&mut *self.shows.lock().unwrap());
        drop(old);
        *self.peer.lock().unwrap() = None;
        self.stop_all(); // pencereler bu PC'de yeniden görünür

        self.push(Ctl::Drop);
        let _ = s.shutdown(Shutdown::Both);
        r
    }

    /// Program kapanırken gizli pencere kalmasın.
    pub fn shutdown(&self) {
        self.stop_all();
        for _ in 0..50 {
            if self.giving.lock().unwrap().is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        audio::stop();
        let mut all = HIDDEN.lock().unwrap();
        all.clear();
        save(&all);
    }
}

/// Öbür PC'deyken bu ekranda görünmesin ama çizilmeye devam etsin: pencere kapatılmaz,
/// neredeyse saydam yapılır. Program beklenmedik biçimde kapanırsa diye ne yapıldığı
/// dosyaya yazılır ve bir sonraki açılışta pencere geri getirilir.
struct Hidden {
    hwnd: isize,
    added: u32,
    top: bool,
}

static HIDDEN: Mutex<Vec<Hidden>> = Mutex::new(Vec::new());

fn note() -> std::path::PathBuf {
    crate::dir().join("yanyana.gizli")
}

fn save(v: &[Hidden]) {
    if v.is_empty() {
        let _ = std::fs::remove_file(note());
        return;
    }
    let line = |h: &Hidden| format!("{} {} {} {}\n", h.hwnd, h.added, h.top as u8, pid(h.hwnd));
    let _ = std::fs::write(note(), v.iter().map(line).collect::<String>());
}

fn pid(h: isize) -> u32 {
    let mut p = 0;
    unsafe { GetWindowThreadProcessId(h as HWND, &mut p) };
    p
}

/// Öbür PC'nin penceresini gösteren kendi vekilimiz mi?
fn is_proxy(h: isize) -> bool {
    let mut c = [0u16; 32];
    let n = unsafe { GetClassNameW(h as HWND, c.as_mut_ptr(), 32) }.max(0) as usize;
    pid(h) == unsafe { GetCurrentProcessId() } && String::from_utf16_lossy(&c[..n]) == viewer::CLASS
}

pub fn is_veiled(h: isize) -> bool {
    HIDDEN.lock().unwrap().iter().any(|x| x.hwnd == h)
}

/// Pencereyi ekrandan gizler, canlı kalır. Olmazsa `false`.
pub fn veil(hwnd: isize) -> bool {
    if is_proxy(hwnd) {
        viewer::cloak(hwnd, true);
        return true;
    }
    let mut all = HIDDEN.lock().unwrap();
    if all.iter().any(|x| x.hwnd == hwnd) {
        return true;
    }
    unsafe {
        let h = hwnd as HWND;
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        if ex & WS_EX_LAYERED != 0 {
            let (mut k, mut a, mut f) = (0, 0, 0);
            // Kendi saydamlığını yöneten pencereye dokunma; iki ekranda da görünsün.
            if GetLayeredWindowAttributes(h, &mut k, &mut a, &mut f) == 0 || (f & LWA_ALPHA != 0 && a != 255) {
                return false;
            }
        }
        let added = (WS_EX_LAYERED | WS_EX_TRANSPARENT) & !ex;
        all.push(Hidden { hwnd, added, top: ex & WS_EX_TOPMOST != 0 });
        save(&all);
        SetWindowLongPtrW(h, GWL_EXSTYLE, (ex | added) as isize);
        if SetLayeredWindowAttributes(h, 0, 1, LWA_ALPHA) == 0 {
            log(t("pencere bu ekranda gizlenemedi (yönetici penceresi olabilir)", "could not hide the window here (it may belong to an administrator)"));
            all.pop(); // Drop eski haline getirir
            save(&all);
            return false;
        }
        // Üstü örtülen programlar çizmeyi bırakabilir; bu yüzden en üstte durur.
        SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
    }
    true
}

pub fn unveil(hwnd: isize) {
    if is_proxy(hwnd) {
        viewer::cloak(hwnd, false);
        return;
    }
    let mut all = HIDDEN.lock().unwrap();
    all.retain(|x| x.hwnd != hwnd);
    save(&all);
}

impl Drop for Hidden {
    fn drop(&mut self) {
        unsafe {
            let h = self.hwnd as HWND;
            SetLayeredWindowAttributes(h, 0, 255, LWA_ALPHA);
            let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
            SetWindowLongPtrW(h, GWL_EXSTYLE, (ex & !self.added) as isize);
            let z = if self.top { HWND_TOPMOST } else { HWND_NOTOPMOST };
            SetWindowPos(h, z, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_ASYNCWINDOWPOS);
        }
    }
}

/// Önceki çalışmadan gizli kalmış pencere varsa geri getirir.
pub fn restore_leftover() {
    let Ok(t) = std::fs::read_to_string(note()) else { return };
    for l in t.lines() {
        let v: Vec<i64> = l.split(' ').filter_map(|x| x.parse().ok()).collect();
        if let [h, added, top, p] = v[..] {
            if p != 0 && pid(h as isize) == p as u32 {
                drop(Hidden { hwnd: h as isize, added: added as u32, top: top != 0 });
                log(crate::lang::t("gizli kalan pencere geri getirildi", "restored a window that was left hidden"));
            }
        }
    }
    let _ = std::fs::remove_file(note());
}

/// Gösterim ve kontrol parçacıklarının ortak durumu.
struct Hold {
    over: AtomicBool,
}

/// Gösterimi başlatmak için gerekenler.
struct Go {
    line: Line,
    rx: Receiver<Source>,
    keys: Receiver<Vec<u8>>,
    ms: Arc<AtomicU32>,
}

/// Açılması zaman alan parçalar.
struct Ready {
    g: Gpu,
    cap: Capture,
    enc: Encoder,
}

impl Ready {
    fn new(hwnd: isize) -> Result<Ready, String> {
        let make = || {
            let g = Gpu::new()?;
            // Baştan ekran kadar yer açılır: boyutlandırırken hiçbir şey yeniden kurulmaz.
            let room = screen_size();
            let cap = Capture::new(&g, hwnd, room)?;
            let b = bounds(hwnd);
            let size = ((b.right - b.left).max(256) as u32, (b.bottom - b.top).max(256) as u32);
            let canvas = (size.0.max(room.0), size.1.max(room.1));
            let enc = Encoder::new(&g, canvas, enough(size, RATE_START))?;
            Ok(Ready { g, cap, enc })
        };
        make().map_err(|e: windows::core::Error| e.message())
    }
}
/// Gizli pencere yalnızca öbür PC'den kullanılırken tıklanabilir olur; yoksa bu PC'yi
/// kullanan kişi görünmez bir pencereye tıklardı.
fn solid(hwnd: isize, on: bool) {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd as HWND, GWL_EXSTYLE) as u32;
        let to = if on { ex & !WS_EX_TRANSPARENT } else { ex | WS_EX_TRANSPARENT };
        if to != ex {
            SetWindowLongPtrW(hwnd as HWND, GWL_EXSTYLE, to as isize);
        }
    }
}

/// Öbür PC'den gelen fare ve klavyeyi pencereye uygular.
fn control(v: &Video, hwnd: isize, line: &Line, rx: &Receiver<Vec<u8>>, s: &Hold) {
    let mut keys: HashSet<(u16, u16, bool)> = HashSet::new();
    let mut btns = 0u8;
    // Başlığa basıldı: hareketi öbür taraf yapıyor, bırakma da oraya ait.
    let mut theirs = false;
    let point = |b: &[u8], i: usize| -> Option<(i32, i32)> {
        let r = bounds(hwnd);
        let (x, y) = (frac_at(b, i)?, frac_at(b, i + 2)?);
        let at = |f: f32, a: i32, b: i32| a + ((f * (b - a) as f32) as i32).clamp(0, (b - a - 1).max(0));
        Some((at(x, r.left, r.right), at(y, r.top, r.bottom)))
    };
    let mut held: Option<Vec<u8>> = None;
    while let Some(mut m) = held.take().or_else(|| rx.recv().ok()) {
        // Boyutlar birikmesin, yalnızca en yenisi uygulanır.
        while m[0] == IN_SIZE {
            match rx.try_recv() {
                Ok(n) if n[0] == IN_SIZE => m = n,
                Ok(n) => {
                    held = Some(n);
                    break;
                }
                Err(_) => break,
            }
        }
        let b = &m[1..];
        let mut one = || -> Option<()> {
            match m[0] {
                IN_AT if !theirs => {
                    let (x, y) = point(b, 0)?;
                    v.push(Ctl::At { x, y });
                }
                IN_BUTTON => {
                    let (btn, down) = (*b.first()?, *b.get(1)? != 0);
                    let (x, y) = point(b, 2)?;
                    if down && btn == 0 {
                        theirs = false;
                        let code = hit(hwnd, x, y);
                        // Taşıma, küçültme ve kenardan boyutlandırma gösteren tarafta yapılır.
                        if matches!(code, 2 | 8 | 10..=17) {
                            theirs = true;
                            line.send(HIT, &[&code.to_le_bytes()]);
                            return None;
                        }
                    }
                    if !down && btn == 0 && std::mem::take(&mut theirs) {
                        return None;
                    }
                    btns = if down { btns | 1 << btn } else { btns & !(1 << btn) };
                    v.push(Ctl::At { x, y });
                    v.push(Ctl::Button { btn, down });
                }
                IN_WHEEL => v.push(Ctl::Wheel { delta: u16_at(b, 0)? as i16, horizontal: *b.get(2)? != 0 }),
                IN_KEY => {
                    let (vk, scan, ext, down) = (u16_at(b, 0)?, u16_at(b, 2)?, *b.get(4)? != 0, *b.get(5)? != 0);
                    if down {
                        keys.insert((vk, scan, ext));
                    } else {
                        keys.remove(&(vk, scan, ext));
                    }
                    v.push(Ctl::Key { vk, scan, ext, down });
                }
                IN_OVER => {
                    let on = *b.first()? != 0;
                    s.over.store(on, Ordering::SeqCst);
                    if is_veiled(hwnd) {
                        solid(hwnd, on);
                        if on {
                            settle(hwnd);
                        }
                    }
                    v.over(line.no, on);
                }
                IN_SIZE => resize(hwnd, u16_at(b, 0)? as i32, u16_at(b, 2)? as i32),
                IN_MAX => unsafe {
                    let h = hwnd as HWND;
                    if GetWindowLongPtrW(h, GWL_STYLE) as u32 & WS_MAXIMIZEBOX != 0 {
                        ShowWindowAsync(h, if IsZoomed(h) != 0 { SW_RESTORE } else { SW_MAXIMIZE });
                    }
                },
                IN_FOCUS => {
                    if *b.first()? != 0 {
                        unsafe { SetForegroundWindow(hwnd as HWND) };
                    } else {
                        for (vk, scan, ext) in keys.drain() {
                            v.push(Ctl::Key { vk, scan, ext, down: false });
                        }
                    }
                }
                _ => {}
            }
            Some(())
        };
        one();
    }
    // Gösterim bitti: basılı hiçbir şey kalmasın.
    for btn in (0..5).filter(|n| btns & 1 << n != 0) {
        v.push(Ctl::Button { btn, down: false });
    }
    for (vk, scan, ext) in keys {
        v.push(Ctl::Key { vk, scan, ext, down: false });
    }
    v.over(line.no, false);
}

/// `w` x `t` boyutundaki pencere için ekranın içinde kalan en yakın yer. Gizli pencere ekranın
/// dışına taşarsa taşan yerine tıklanamazdı.
fn on_screen(hwnd: isize, x: i32, y: i32, w: i32, t: i32) -> (i32, i32) {
    let m = monitor(hwnd);
    let a = m.rcWork;
    let fits = w <= a.right - a.left && t <= a.bottom - a.top;
    viewer::inside(x, y, w, t, if fits { a } else { m.rcMonitor })
}

fn monitor(hwnd: isize) -> MONITORINFO {
    unsafe {
        let mut m: MONITORINFO = std::mem::zeroed();
        m.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(MonitorFromWindow(hwnd as HWND, MONITOR_DEFAULTTONEAREST), &mut m);
        m
    }
}

/// Pencerenin görünmeyen kenar payıyla birlikte yeri.
fn outer(hwnd: isize) -> RECT {
    let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    unsafe { GetWindowRect(hwnd as HWND, &mut r) };
    r
}

/// Gizli pencereyi bütünüyle ekranın içine alır.
fn settle(hwnd: isize) {
    unsafe {
        let (h, b, r) = (hwnd as HWND, bounds(hwnd), outer(hwnd));
        if IsZoomed(h) != 0 {
            return;
        }
        let (x, y) = on_screen(hwnd, b.left, b.top, b.right - b.left, b.bottom - b.top);
        if (x, y) != (b.left, b.top) {
            let f = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
            SetWindowPos(h, std::ptr::null_mut(), x + r.left - b.left, y + r.top - b.top, 0, 0, f);
        }
    }
}

/// Pencerenin görünen boyutunu değiştirir ve programın uygulamasını bekler: komutlar
/// birikip geriden gelmez.
fn resize(hwnd: isize, w: i32, t: i32) {
    unsafe {
        let h = hwnd as HWND;
        if IsHungAppWindow(h) != 0 {
            return;
        }
        if IsZoomed(h) != 0 {
            ShowWindowAsync(h, SW_RESTORE);
            for _ in 0..20 {
                if IsZoomed(h) == 0 {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        let (b, r) = (bounds(hwnd), outer(hwnd));
        let (x, y) = on_screen(hwnd, b.left, b.top, w, t);
        let (dw, dt) = (r.right - r.left - (b.right - b.left), r.bottom - r.top - (b.bottom - b.top));
        let f = SWP_NOZORDER | SWP_NOACTIVATE;
        SetWindowPos(h, std::ptr::null_mut(), x + r.left - b.left, y + r.top - b.top, w + dw, t + dt, f);
    }
}

/// `LIMITS` içeriği: bayraklar (1: boyutlanabilir, 2: büyütülmüş), en küçük ve en büyük boyut.
fn limits(hwnd: isize, flags: u8) -> [u8; 9] {
    unsafe {
        let metric = |a, b| POINT { x: GetSystemMetrics(a), y: GetSystemMetrics(b) };
        let mut i: MINMAXINFO = std::mem::zeroed();
        i.ptMinTrackSize = metric(SM_CXMINTRACK, SM_CYMINTRACK);
        i.ptMaxTrackSize = metric(SM_CXMAXTRACK, SM_CYMAXTRACK);
        let mut r = 0;
        let l = &mut i as *mut _ as LPARAM;
        SendMessageTimeoutW(hwnd as HWND, WM_GETMINMAXINFO, 0, l, SMTO_ABORTIFHUNG, 50, &mut r);
        let (b, o, m) = (bounds(hwnd), outer(hwnd), monitor(hwnd).rcMonitor);
        let (dw, dt) = (o.right - o.left - (b.right - b.left), o.bottom - o.top - (b.bottom - b.top));
        // Pencere tam bu sırada kapandıysa ölçüler sıfır gelir.
        let (most_w, most_t) = ((m.right - m.left).max(100), (m.bottom - m.top).max(100));
        let min = ((i.ptMinTrackSize.x - dw).clamp(60, most_w), (i.ptMinTrackSize.y - dt).clamp(40, most_t));
        let max = ((i.ptMaxTrackSize.x - dw).clamp(min.0, most_w), (i.ptMaxTrackSize.y - dt).clamp(min.1, most_t));
        let mut out = [flags; 9];
        for (k, v) in [min.0, min.1, max.0, max.1].into_iter().enumerate() {
            out[1 + k * 2..3 + k * 2].copy_from_slice(&(v as u16).to_le_bytes());
        }
        out
    }
}
/// Sesi aktarılacak program; masaüstü (explorer) bütün programların anası olduğu için hariç.
fn sound_owner(hwnd: isize) -> Option<u32> {
    unsafe {
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        // Mağaza uygulamalarının penceresi başka bir sürecin çerçevesindedir.
        let core = wide("Windows.UI.Core.CoreWindow");
        let c = FindWindowExW(hwnd as HWND, std::ptr::null_mut(), core.as_ptr(), std::ptr::null());
        let p = pid(if c.is_null() { hwnd } else { c as isize });
        let shell = pid(GetShellWindow() as isize);
        (p != 0 && p != shell && p != GetCurrentProcessId()).then_some(p)
    }
}

/// Sesi hızlı kanaldan yollar. Her parça kısa süre sonra bir kez daha gider: tek kayıp duyulmaz.
fn send_sound(line: Line, pid: u32) -> Option<audio::Source> {
    let old: Mutex<VecDeque<Vec<u8>>> = Default::default();
    audio::Source::new(pid, move |n, d| {
        let m = [&[line.no], &n.to_le_bytes()[..], d].concat();
        let wire = &line.peer.wire;
        if !wire.works() {
            line.peer.raw(SOUND, &[&m]);
            return;
        }
        wire.send(W_SOUND, &[&m]);
        let mut q = old.lock().unwrap();
        q.push_back(m);
        if q.len() > 2 {
            wire.send(W_SOUND, &[&q.pop_front().unwrap()]);
        }
    })
}

/// Noktada pencerenin hangi parçası var (HTCAPTION, HTMINBUTTON...). Üzerinde menü gibi
/// başka bir pencere varsa 1: olduğu gibi tıklanır.
fn hit(hwnd: isize, x: i32, y: i32) -> u32 {
    unsafe {
        let top = GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) as isize;
        if top != hwnd {
            return 1;
        }
        let mut r = 0;
        let l = (y as isize & 0xffff) << 16 | (x as isize & 0xffff);
        let ok = SendMessageTimeoutW(hwnd as HWND, WM_NCHITTEST, 0, l, SMTO_ABORTIFHUNG, 50, &mut r);
        if ok == 0 {
            1
        } else {
            r as u32
        }
    }
}

/// Gecikme özeti; ms cinsinden.
#[derive(Default)]
struct Stats {
    total: Vec<f32>,
    encode: Vec<f32>,
    view: Vec<f32>,
    bytes: usize,
    since: Option<Instant>,
}

fn mid(v: &mut [f32], p: f32) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f32::total_cmp);
    v[((v.len() - 1) as f32 * p) as usize]
}

impl Stats {
    fn report(&mut self, rtt: i64) {
        let secs = self.since.map_or(1.0, |t| t.elapsed().as_secs_f32()).max(0.1);
        if self.total.len() > 5 {
            log(&tf!(
                "görüntü: {:.0} kare/sn, gecikme ortanca {:.0} ms, %95 {:.0} ms, en çok {:.0} ms \
                 (sıkıştırma {:.1}, açma ve çizme {:.1}, ağ gidiş-dönüş {:.1}), {:.1} Mbps",
                "picture: {:.0} fps, delay median {:.0} ms, 95% {:.0} ms, max {:.0} ms \
                 (encode {:.1}, decode and draw {:.1}, round trip {:.1}), {:.1} Mbps",
                self.total.len() as f32 / secs,
                mid(&mut self.total, 0.5),
                mid(&mut self.total, 0.95),
                mid(&mut self.total, 1.0),
                mid(&mut self.encode, 0.5),
                mid(&mut self.view, 0.5),
                rtt as f32 / 10_000.0,
                self.bytes as f32 * 8.0 / 1e6 / secs
            ));
        }
        *self = Stats { since: Some(Instant::now()), ..Default::default() };
    }
}

/// Menü ve iletişim kutusu gibi, ana pencerenin üzerinde açılan ayrı pencereler.
struct Extra {
    hwnd: isize,
    cap: Capture,
    last: Option<Frame>,
    at: (i32, i32),
}

fn popups(main: isize) -> Vec<isize> {
    struct Find {
        main: isize,
        thread: u32,
        found: Vec<isize>,
    }
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
        let f = &mut *(l as *mut Find);
        if h as isize == f.main || IsWindowVisible(h) == 0 || IsIconic(h) != 0 || cloaked(h) || is_veiled(h as isize) {
            return 1;
        }
        // Başka bir pencereye bağlı olan (öbür penceresinin menüsü gibi) buraya ait değildir.
        let root = GetAncestor(h, GA_ROOTOWNER) as isize;
        let owned = root == f.main;
        let style = GetWindowLongPtrW(h, GWL_STYLE) as u32;
        let same = GetWindowThreadProcessId(h, null_pid()) == f.thread;
        if owned || (root == h as isize && same && style & WS_POPUP != 0 && style & WS_CAPTION != WS_CAPTION) {
            let (a, b) = (bounds(h as isize), bounds(f.main));
            let meets = a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top;
            if meets && a.right - a.left > 4 && a.bottom - a.top > 4 {
                f.found.push(h as isize);
            }
        }
        1
    }
    let thread = unsafe { GetWindowThreadProcessId(main as HWND, null_pid()) };
    let mut f = Find { main, thread, found: vec![] };
    unsafe { EnumWindows(Some(each), &mut f as *mut _ as LPARAM) };
    f.found.reverse(); // alttan üste
    f.found.truncate(6);
    f.found
}

fn null_pid() -> *mut u32 {
    std::ptr::null_mut()
}

unsafe fn cloaked(h: HWND) -> bool {
    let mut c = 0u32;
    DwmGetWindowAttribute(h, 14, &mut c as *mut _ as *mut _, 4);
    c != 0
}

/// Açılıp kapanan küçük pencereleri izler. Görüntü değiştiyse `true`.
fn follow_popups(g: &Gpu, main: isize, v: &mut Vec<Extra>) -> bool {
    let now = popups(main);
    let before = v.len();
    v.retain(|e| now.contains(&e.hwnd));
    let mut changed = v.len() != before;
    for h in now {
        if !v.iter().any(|e| e.hwnd == h) {
            if let Ok(cap) = Capture::new(g, h, (0, 0)) {
                v.push(Extra { hwnd: h, cap, last: None, at: (0, 0) });
            }
        }
    }
    let b = bounds(main);
    for e in v {
        let q = bounds(e.hwnd);
        let at = (q.left - b.left, q.top - b.top);
        changed |= at != e.at;
        e.at = at;
    }
    changed
}

fn stream(
    v: &Video, hwnd: isize, line: &Line, rx: &Receiver<Source>, s: &Hold, ready: Ready, live_ms: &AtomicU32,
) -> Result<(), String> {
    let e = |e: windows::core::Error| e.message();
    let (no, peer) = (line.no, &line.peer);
    let Ready { g, mut cap, enc } = ready;
    let b = bounds(hwnd);
    log(&tf!("görüntü başladı: {}x{}, {} ({})", "picture started: {}x{}, {} ({})", b.right - b.left, b.bottom - b.top, enc.name, g.name));
    let mut enc = Some(enc);
    // Kapanması ses ayarını geri almayı da bekler; görüntüyü bekletmesin diye ayrı bırakılır.
    struct Sound(Option<audio::Source>);
    impl Drop for Sound {
        fn drop(&mut self) {
            let s = self.0.take();
            thread::spawn(move || drop(s));
        }
    }
    let mut sound = Sound(None);
    let mut sound_at = Instant::now() - Duration::from_secs(9);
    // Hız, canlı pencereler arasında bölüşülür.
    let mut others = 1;
    let mut told = u8::MAX;
    let mut stats = Stats { since: Some(Instant::now()), ..Default::default() };
    let (mut id, mut done, mut refine) = (0u32, 0u32, 0u32);
    let mut rate = Rate::new();
    let mut key = true;
    let mut slow = 0;
    let mut shown = (256, 256);
    // Yoldaki karelerin yakalanma anı; netleştirme kareleri gecikmeye sayılmaz.
    let mut sent: HashMap<u32, Option<i64>> = Default::default();
    let (mut rtt, mut last_rtt) = (0i64, 0i64);
    let mut echo = Instant::now() - Duration::from_secs(9);
    let mut last_ack = Instant::now();
    let mut hide_tried = false;
    let mut extras: Vec<Extra> = vec![];
    let mut looked = Instant::now();
    let mut main: Option<Frame> = None;
    let mut shape = u32::MAX;
    let mut recent = 0.0f32;
    loop {
        // Gelen haberler; yol doluysa yer açılana kadar bekle.
        loop {
            let full = id - done >= MAX_IN_FLIGHT;
            let wait = if full { Duration::from_millis(200) } else { Duration::ZERO };
            match rx.recv_timeout(wait) {
                Ok(Source::KeyFrame) => {
                    // Yoldakilerden vazgeçildi; hemen baştan başlayan bir kare.
                    (key, done, refine) = (true, id, refine.max(1));
                    last_ack = Instant::now();
                }
                Ok(Source::Ack { id: n, view_us, when }) => {
                    done = done.max(n);
                    let id = n;
                    last_ack = Instant::now();
                    if !std::mem::replace(&mut hide_tried, true) {
                        // Öbür PC'de göründü; artık burada görünmesin.
                        if !is_veiled(hwnd) {
                            anim::send(Cmd::Leave { hwnd, grab: (0.5, 0.5), from: bounds(hwnd) });
                        }
                    }
                    if let Some(Some(at)) = sent.remove(&id) {
                        // Onayın dönüş yolu gecikmeye dahil değil.
                        let ms = (when - at - rtt / 2) as f32 / 10_000.0;
                        recent = if recent == 0.0 { ms } else { recent * 0.9 + ms * 0.1 };
                        stats.total.push(ms);
                        stats.view.push(view_us as f32 / 1000.0);
                    }
                }
                Ok(Source::Rtt(t)) => {
                    last_rtt = t;
                    rtt = if rtt == 0 { t } else { t.min(rtt + rtt / 10) }
                }
                Ok(Source::Stop) | Err(RecvTimeoutError::Disconnected) => {
                    stats.report(rtt);
                    return Ok(());
                }
                Err(RecvTimeoutError::Timeout) if full => {
                    if last_ack.elapsed() > Duration::from_secs(5) {
                        return Err(t("öbür PC görüntüyü açamıyor", "the other PC cannot decode the picture").into());
                    }
                }
                Err(RecvTimeoutError::Timeout) => break,
            }
        }
        if unsafe { IsWindow(hwnd as HWND) } == 0 {
            unveil(hwnd); // pencere kapandı, kaydı silinsin
            stats.report(rtt);
            return Ok(());
        }
        if echo.elapsed() > Duration::from_millis(500) {
            echo = Instant::now();
            live_ms.store(recent.round() as u32, Ordering::Relaxed);
            line.send(DELAY, &[&(recent.round() as u32).to_le_bytes()]);
            if !line.send(ECHO, &[&clock().to_le_bytes()]) {
                return Ok(());
            }
        }
        let loss = v.loss.load(Ordering::Relaxed) as f32 / 1000.0;
        let n = v.giving.lock().unwrap().len().max(1);
        if rate.update(Instant::now(), loss, last_rtt as f32 / 10_000.0) || n != others {
            others = n;
            if let Some(x) = &enc {
                x.set_rate(enough(shown, rate.bps / others as f32));
            }
        }
        if hide_tried && sound.0.is_none() && sound_at.elapsed() > Duration::from_millis(300) {
            sound_at = Instant::now();
            sound.0 = sound_owner(hwnd).and_then(|p| send_sound(line.clone(), p));
        }
        let flags = unsafe {
            let style = GetWindowLongPtrW(hwnd as HWND, GWL_STYLE) as u32;
            (style & WS_THICKFRAME != 0) as u8 | ((IsZoomed(hwnd as HWND) != 0) as u8) << 1
        };
        if flags != told {
            told = flags;
            line.send(LIMITS, &[&limits(hwnd, flags)]);
        }
        if stats.since.is_some_and(|t| t.elapsed() > REPORT_EVERY) {
            stats.report(rtt);
        }
        let over = s.over.load(Ordering::Relaxed);
        if over {
            if is_veiled(hwnd) {
                solid(hwnd, true);
            }
            let now = viewer::cursor_shape();
            if now != shape {
                shape = now;
                line.send(CURSOR, &[&shape.to_le_bytes()]);
            }
        }
        let mut changed = false;
        if looked.elapsed() > Duration::from_millis(30) {
            looked = Instant::now();
            changed = follow_popups(&g, hwnd, &mut extras);
        }

        let wait = match () {
            _ if changed => Duration::ZERO,
            _ if !extras.is_empty() => Duration::from_millis(8),
            _ if over => Duration::from_millis(30),
            _ if refine > 0 => REFINE_EVERY,
            _ => Duration::from_millis(100),
        };
        let frame = cap.next(wait).map_err(e)?;
        for x in &mut extras {
            if let Ok(Some(f)) = x.cap.next(Duration::ZERO) {
                x.last = Some(f);
                changed = true;
            }
        }
        let begun = Instant::now();
        let at = frame.as_ref().map(|f| f.at);
        if let Some(f) = frame {
            let need = (f.size.0 & !1, f.size.1 & !1);
            if enc.as_ref().is_none_or(|x| need.0 > x.size.0 || need.1 > x.size.1) {
                let big = screen_size();
                let canvas = (need.0.max(big.0), need.1.max(big.1));
                drop(enc.take()); // önce eskisi bırakılsın
                let n = Encoder::new(&g, canvas, enough(need, rate.bps / others as f32)).map_err(e)?;
                enc = Some(n);
                key = true;
            }
            if need != shown {
                shown = need;
                if let Some(x) = &enc {
                    x.set_rate(enough(shown, rate.bps / others as f32));
                }
            }
            main = Some(f);
            changed = true;
        }
        let (Some(x), Some(f)) = (enc.as_mut(), main.as_ref()) else { continue };
        if changed {
            let top: Vec<_> = extras.iter().filter_map(|e| Some((e.last.as_ref()?, e.at))).collect();
            x.load(&g, f, &top).map_err(e)?;
            refine = REFINE;
        } else if refine > 0 {
            refine -= 1;
            if key {
                let top: Vec<_> = extras.iter().filter_map(|e| Some((e.last.as_ref()?, e.at))).collect();
                x.load(&g, f, &top).map_err(e)?;
            }
        } else {
            continue;
        }
        let Some(p) = x.encode(key).map_err(e)? else { continue };
        if at.is_some() {
            stats.encode.push(begun.elapsed().as_secs_f32() * 1000.0);
        }
        id += 1;
        stats.bytes += p.data.len();
        sent.insert(id, at);
        key = false;
        let small = |s: (u32, u32)| (s.0 as u16, s.1 as u16);
        let m = Meta {
            stream: no,
            id,
            len: p.data.len() as u32,
            size: small((f.size.0 & !1, f.size.1 & !1)),
            canvas: small(x.size),
            key: p.key,
            spare: spares(loss, p.data.len()),
        };
        if peer.wire.works() {
            v.sent.frame(&peer.wire, W_SHARD, &m, &p.data);
        } else {
            slow += 1;
            if slow == 1 {
                log(t("görüntü asıl bağlantıdan gidiyor (hızlı kanal hazır değil)", "sending the picture over the main connection (fast channel not ready)"));
            }
            let n = |v: u16| (v as u32).to_le_bytes();
            let at = [n(m.size.0), n(m.size.1), n(m.canvas.0), n(m.canvas.1)].concat();
            if !line.raw(FRAME, &[&id.to_le_bytes(), &at, &[p.key as u8], &p.data]) {
                return Ok(());
            }
        }
    }
}

fn screen_size() -> (u32, u32) {
    unsafe { (GetSystemMetrics(SM_CXSCREEN) as u32 & !1, GetSystemMetrics(SM_CYSCREEN) as u32 & !1) }
}

fn title(h: HWND) -> String {
    let mut b = [0u16; 200];
    let n = unsafe { GetWindowTextW(h, b.as_mut_ptr(), b.len() as i32) };
    String::from_utf16_lossy(&b[..n.max(0) as usize])
}

/// Gösterilebilecek pencereler: görünür, başlığı olan, simge durumunda olmayan.
pub fn windows_list() -> Vec<(isize, String)> {
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
        let v = &mut *(l as *mut Vec<(isize, String)>);
        let tool = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW != 0;
        if IsWindowVisible(h) != 0
            && IsIconic(h) == 0
            && !cloaked(h)
            && !tool
            && !is_veiled(h as isize)
            && pid(h as isize) != GetCurrentProcessId()
        {
            let t = title(h);
            if !t.is_empty() && t != "Program Manager" {
                v.push((h as isize, t));
            }
        }
        1
    }
    let mut v: Vec<(isize, String)> = Vec::new();
    unsafe { EnumWindows(Some(each), &mut v as *mut _ as LPARAM) };
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::Net;
    use std::mem::zeroed;
    use std::net::TcpListener;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Graphics::Gdi::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// Sürekli değişen bir deneme penceresi.
    fn moving_window(stop: Arc<AtomicBool>, x: i32, y: i32) -> isize {
        let (tx, rx) = channel();
        thread::spawn(move || unsafe {
            let c = wide("STATIC");
            let h = CreateWindowExW(
                WS_EX_NOACTIVATE, c.as_ptr(), wide("deneme").as_ptr(), WS_POPUP | WS_VISIBLE,
                x, y, 1000, 600, null_mut(), null_mut(), null_mut(), null(),
            );
            tx.send(h as isize).unwrap();
            let mut n = 0i32;
            let mut m: MSG = zeroed();
            while !stop.load(Ordering::Relaxed) {
                while PeekMessageW(&mut m, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&m);
                }
                let dc = GetDC(h);
                let r = RECT { left: 0, top: 0, right: 1280, bottom: 720 };
                let b = CreateSolidBrush(((n * 3) & 0xff) as u32 | 0x40_20_00);
                FillRect(dc, &r, b);
                DeleteObject(b);
                for y in 0..30 {
                    let t = wide(&format!("Yanyana deneme satırı {} ğüşıöç", n + y));
                    TextOutW(dc, (n * 7 + y * 40) % 900, y * 24, t.as_ptr(), t.len() as i32 - 1);
                }
                ReleaseDC(h, dc);
                n += 1;
                thread::sleep(Duration::from_millis(16));
            }
            DestroyWindow(h);
        });
        rx.recv().unwrap()
    }

    #[test]
    fn fractions_survive() {
        for v in [0.0, 0.25, 1.0] {
            assert!((frac_at(&frac(v), 0).unwrap() - v).abs() < 0.0001);
        }
        assert_eq!(frac_at(&[1], 0), None);
    }

    /// Gerçek ekran ve ekran kartı ister, bu yüzden yalnızca istenince çalışır.
    #[test]
    #[ignore]
    fn live_picture_on_one_pc() {
        crate::gpu::warm_up().join().unwrap();
        // İstenirse kötü ağ benzetimi: YANYANA_KAYIP, binde kaç paket kaybolsun.
        let loss = std::env::var("YANYANA_KAYIP").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        crate::net::TEST_LOSS.store(loss, Ordering::Relaxed);
        let (a, b) = (Video::new(), Video::new());
        let net = |v: &Arc<Video>| {
            let n = Net::new([8; 32], Arc::new(|_| {}), Arc::new(|_| {}));
            let v = v.clone();
            n.set_video(Arc::new(move |s, t| v.run(s, t)));
            n
        };
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        net(&a).run_server(l, |_| {});
        net(&b).run_client(addr, |_| {});
        while a.peer.lock().unwrap().is_none() {
            thread::sleep(Duration::from_millis(20));
        }
        let stop = Arc::new(AtomicBool::new(false));
        // İkincisi ekranın kenarına yakın: büyürse taşmamalı.
        let (h, k) = (moving_window(stop.clone(), 100, 100), moving_window(stop.clone(), 700, 350));
        let ex = |h: isize| unsafe { GetWindowLongPtrW(h as HWND, GWL_EXSTYLE) as u32 };
        let before = (ex(h), ex(k));
        a.give(h, None);
        a.give(k, None);
        thread::sleep(Duration::from_secs(6));
        let n = a.shown.load(Ordering::Relaxed);
        assert!(ex(h) & ex(k) & WS_EX_LAYERED != 0, "kaynakta gizlenmedi");
        assert_eq!((a.status().len(), b.status().len()), (2, 2));
        let size = |h| { let r = bounds(h); (r.right - r.left, r.bottom - r.top) };
        let no = |h| a.giving.lock().unwrap().iter().find(|g| g.hwnd == h).unwrap().no;
        let shown = |no| size(b.shows.lock().unwrap().iter().find(|s| s.no == no).unwrap().viewer.hwnd());
        let (nh, nk) = (no(h), no(k));
        let ask = |no, (w, t): (i32, i32)| {
            b.line(no, INPUT, &[&[IN_SIZE], &(w as u16).to_le_bytes(), &(t as u16).to_le_bytes()]);
        };
        // Hızlı boyutlandırma: görüntü bu sırada da akmalı.
        let from = a.shown.load(Ordering::Relaxed);
        for i in 0..60 {
            ask(nk, (800 + i * 10, 500 + i * 5));
            thread::sleep(Duration::from_millis(16));
        }
        let during = a.shown.load(Ordering::Relaxed) - from;
        ask(nh, (900, 500));
        thread::sleep(Duration::from_millis(1200));
        assert_eq!((size(h), size(k)), ((900, 500), (1390, 795)), "kaynak boyutlanmadı");
        assert_eq!((shown(nh), shown(nk)), ((900, 500), (1390, 794)), "gösterilen pencere uymadı");
        let (r, s) = (bounds(k), monitor(k).rcWork);
        assert!(r.right <= s.right && r.bottom <= s.bottom, "kaynak ekranın dışına taştı");
        // Biri dönünce öteki sürmeli.
        b.send_home(nh, false);
        thread::sleep(Duration::from_millis(1200));
        assert_eq!(ex(h), before.0, "pencere eski haline dönmedi");
        assert!(ex(k) & WS_EX_LAYERED != 0 && a.status().len() == 1 && b.status().len() == 1);
        let from = a.shown.load(Ordering::Relaxed);
        thread::sleep(Duration::from_secs(1));
        let alone = a.shown.load(Ordering::Relaxed) - from;
        b.bring_back();
        thread::sleep(Duration::from_millis(1500));
        assert_eq!(ex(k), before.1, "pencere eski haline dönmedi");
        assert!(a.status().is_empty() && b.status().is_empty());
        // Program öbür PC'deyken kapanırsa gösterim de kapanmalı.
        a.give(h, None);
        thread::sleep(Duration::from_millis(1500));
        assert_eq!(b.status().len(), 1);
        stop.store(true, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(1500));
        assert!(a.status().is_empty() && b.status().is_empty(), "kapanan pencere gösterimde kaldı");
        assert!(!is_veiled(h) && !note().exists());
        println!("SONUC iki pencere 6 sn: {n} kare, boyutlanırken: {during}, tek kalınca: {alone}");
        assert!(n > 250 && during > 60 && alone > 25, "görüntü akmadı");
    }
}
