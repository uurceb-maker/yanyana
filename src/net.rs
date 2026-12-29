//! Şifreli bağlantı. Koparsa kendiliğinden yeniden kurulur.
//! Noise NNpsk0: iki taraf da aynı gizli anahtara sahip olmalı, yoksa el sıkışma başarısız olur.

use crate::lang::t;
use crate::proto::{decode_all, push_coalesced, Msg};
use snow::{Builder, StatelessTransportState};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const PATTERN: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
const PING_EVERY: Duration = Duration::from_millis(500);
/// Fare geçişteyken ve boştayken hızlı paket aralığı.
const ACTIVE_EVERY: Duration = Duration::from_millis(8);
const IDLE_EVERY: Duration = Duration::from_millis(250);
/// Hareket paketleri arasındaki en kısa süre (saniyede en çok ~250).
const MOVE_EVERY: Duration = Duration::from_millis(4);
/// Hızlı kanal çalışırken konumun TCP'den de gönderilme aralığı.
const TCP_POS_EVERY: Duration = Duration::from_millis(40);
const STALL: Duration = Duration::from_millis(50);
const DEAD_AFTER: Duration = Duration::from_secs(3);
const RETRY: Duration = Duration::from_millis(400);
const MAX_PENDING: usize = 8;
const MAX_BATCH: usize = 512;
/// En uzun pano yazısı (bayt).
pub const MAX_CLIP: usize = 1_000_000;
/// Pano parçaları kendi çerçevesinde gider: [CLIP, son parça mı, yazı...].
const CLIP: u8 = 200;
const CLIP_CHUNK: usize = 16_000;

#[derive(Debug, PartialEq)]
pub enum Event {
    Up(u64),
    Down(u64),
    Msg(u64, Msg),
    /// Öbür PC'de kopyalanan yazı.
    Clip(String),
}

type OnEvent = Arc<dyn Fn(Event) + Send + Sync>;
/// Dosya bağlantısını bitene kadar yürütür.
pub type OnFiles = Arc<dyn Fn(TcpStream, StatelessTransportState) -> io::Result<()> + Send + Sync>;

/// Bağlantının ne için açıldığı; ilk el sıkışma mesajında şifreli gider.
const ROLE_INPUT: u8 = 0;
const ROLE_FILES: u8 = 1;
const ROLE_VIDEO: u8 = 2;

/// Uzun mesajlar bu boyda parçalara bölünür.
const FRAG: usize = 65_000;
const MAX_MESSAGE: usize = 32 << 20;

struct Current {
    link: Arc<Link>,
    tx: Sender<Msg>,
    stream: TcpStream,
}

#[derive(Clone)]
pub struct Net {
    current: Arc<Mutex<Option<Current>>>,
    next_id: Arc<AtomicU64>,
    active: Arc<AtomicBool>,
    clip: Arc<Mutex<Option<String>>>,
    key: [u8; 32],
    log: Arc<dyn Fn(String) + Send + Sync>,
    on_event: OnEvent,
    files: Arc<Mutex<Option<OnFiles>>>,
    video: Arc<Mutex<Option<OnFiles>>>,
}

fn bad(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

pub fn write_frame(s: &mut TcpStream, body: &[u8]) -> io::Result<()> {
    let mut f = Vec::with_capacity(body.len() + 2);
    f.extend((body.len() as u16).to_be_bytes());
    f.extend(body);
    s.write_all(&f)
}

pub fn read_frame(s: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 2];
    s.read_exact(&mut len)?;
    let mut b = vec![0u8; u16::from_be_bytes(len) as usize];
    s.read_exact(&mut b)?;
    Ok(b)
}

/// `dial`: bağlanan taraf isek açtığımız bağlantının türü.
fn handshake(s: &mut TcpStream, key: &[u8; 32], dial: Option<u8>) -> io::Result<(StatelessTransportState, u8)> {
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(DEAD_AFTER))?;
    s.set_write_timeout(Some(DEAD_AFTER))?;
    let b = Builder::new(PATTERN.parse().map_err(bad)?).psk(0, key);
    let mut hs = if dial.is_some() { b.build_initiator() } else { b.build_responder() }.map_err(bad)?;
    let mut buf = [0u8; 1024];
    let role;
    if let Some(r) = dial {
        role = r;
        let n = hs.write_message(&[r], &mut buf).map_err(bad)?;
        write_frame(s, &buf[..n])?;
        hs.read_message(&read_frame(s)?, &mut buf).map_err(bad)?;
    } else {
        let n = hs.read_message(&read_frame(s)?, &mut buf).map_err(bad)?;
        if n != 1 {
            return Err(bad(t("sürüm uyuşmuyor", "version mismatch")));
        }
        role = buf[0];
        let n = hs.write_message(&[], &mut buf).map_err(bad)?;
        write_frame(s, &buf[..n])?;
    }
    Ok((hs.into_stateless_transport_mode().map_err(bad)?, role))
}

/// Gelen toplam hareketi farka çevirir. Aynı bilgi iki yoldan gelebilir; eski olan atılır.
#[derive(Default)]
struct Track {
    seq: u32,
    x: i32,
    y: i32,
    /// Son uygulanan sıralı mesaj (tıklama, tuş...).
    ev: u32,
}

impl Track {
    fn step(&mut self, seq: u32, x: i32, y: i32) -> Option<Msg> {
        if seq <= self.seq {
            return None;
        }
        let (dx, dy) = (x.wrapping_sub(self.x), y.wrapping_sub(self.y));
        (self.seq, self.x, self.y) = (seq, x, y);
        (dx != 0 || dy != 0).then_some(Msg::Move { dx, dy })
    }
}

/// Kontrol sırasında hızlı kanalın kalitesi.
#[derive(Default)]
struct Quality {
    last: Option<Instant>,
    packets: u32,
    lost: u64,
    stalls: u32,
    worst: Duration,
}

/// Bir bağlantıdaki iş parçacıklarının ortak durumu.
struct Link {
    id: u64,
    alive: AtomicBool,
    start: Instant,
    /// Karşıdan hızlı paket alınan / bizimkinin ulaştığının bildirildiği son an (ms, 0: hiç).
    got: AtomicU64,
    acked: AtomicU64,
    track: Mutex<Track>,
    /// Karşının uyguladığı ve bizim uyguladığımız son sıralı mesaj.
    ev_acked: AtomicU32,
    ev_done: AtomicU32,
    quality: Mutex<Quality>,
}

impl Link {
    fn ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64 + 1
    }
    fn recent(&self, a: &AtomicU64) -> bool {
        let v = a.load(Ordering::Relaxed);
        v != 0 && self.ms().saturating_sub(v) < 1000
    }
}

/// UDP ve TCP aynı anahtarı kullanır; sayaçlar hiç çakışmasın diye UDP'ninki bu bitle başlar.
pub const UDP_NONCE: u64 = 1 << 62;

/// Yalnızca deneme için: hızlı paketlerin binde kaçı atılsın.
pub static TEST_LOSS: AtomicU32 = AtomicU32::new(0);

pub fn is_dropped(nonce: u64) -> bool {
    let p = TEST_LOSS.load(Ordering::Relaxed);
    p > 0 && (nonce.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) % 1000 < p as u64
}

/// Bilgisayar yoğunken fare paketleri sıra beklemesin.
fn hurry() {
    use windows_sys::Win32::System::Threading::*;
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
}

/// Bir hızlı pakette taşınan en çok onaylanmamış mesaj.
const MAX_REPEAT: usize = 40;

struct Writer {
    s: TcpStream,
    udp: UdpSocket,
    t: Arc<StatelessTransportState>,
    link: Arc<Link>,
    active: Arc<AtomicBool>,
    clip: Arc<Mutex<Option<String>>>,
}

impl Writer {
    fn run(mut self, rx: Receiver<Msg>) {
        hurry();
        let _ = self.pump(rx);
        self.link.alive.store(false, Ordering::Relaxed);
        let _ = self.s.shutdown(Shutdown::Both);
    }

    fn pump(&mut self, rx: Receiver<Msg>) -> Option<()> {
        let mut out = vec![0u8; 65535];
        let (mut tcp_nonce, mut udp_nonce) = (0u64, UDP_NONCE);
        let (mut seq, mut x, mut y) = (0u32, 0i32, 0i32);
        let mut tcp_seq = 0u32;
        // Karşının aldığını henüz bildirmediği tıklama ve tuşlar.
        let mut events: VecDeque<(Msg, Msg)> = VecDeque::new();
        let mut ev = 0u32;
        let mut sent_at = Instant::now();
        let mut tcp_at = Instant::now();
        // Gönderilen pano yazısı ve nereye kadar gittiği.
        let mut clip: Option<(Vec<u8>, usize)> = None;
        loop {
            let wait = if clip.is_some() {
                Duration::ZERO
            } else if self.active.load(Ordering::Relaxed) || !events.is_empty() {
                ACTIVE_EVERY
            } else {
                IDLE_EVERY
            };
            let mut batch = Vec::new();
            match rx.recv_timeout(wait) {
                Ok(m) => batch.push(m),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return None,
            }
            let drain = |batch: &mut Vec<Msg>| {
                while batch.len() < MAX_BATCH {
                    match rx.try_recv() {
                        Ok(m) => push_coalesced(batch, m),
                        Err(_) => break,
                    }
                }
            };
            drain(&mut batch);
            // Yalnızca hareket varsa paketleri seyrelt; tıklama ve tuşlar beklemez.
            if !batch.is_empty() && batch.iter().all(|m| matches!(m, Msg::Move { .. })) {
                if let Some(rest) = MOVE_EVERY.checked_sub(sent_at.elapsed()) {
                    thread::sleep(rest);
                    drain(&mut batch);
                }
            }

            let heard = self.link.recent(&self.link.got);
            let mut clip_start = false;
            let mut plain = Vec::new();
            for m in batch {
                match m {
                    Msg::Move { dx, dy } => {
                        (x, y) = (x.wrapping_add(dx), y.wrapping_add(dy));
                        seq += 1;
                    }
                    Msg::Ping => {}
                    Msg::ClipReady => {
                        if let Some(s) = self.clip.lock().unwrap().take() {
                            clip = Some((s.into_bytes(), 0));
                            clip_start = true;
                        }
                    }
                    m @ Msg::UdpPort { .. } => m.encode(&mut plain),
                    m => {
                        // Tıklama doğru yere gitsin diye o andaki konumla birlikte.
                        ev += 1;
                        let mark = Msg::Mark { n: ev, seq, x, y };
                        mark.encode(&mut plain);
                        m.encode(&mut plain);
                        tcp_seq = seq;
                        events.push_back((mark, m));
                    }
                }
            }

            let acked = self.link.ev_acked.load(Ordering::Relaxed);
            while events.front().is_some_and(|e| matches!(e.0, Msg::Mark { n, .. } if n <= acked)) {
                events.pop_front();
            }
            let mut dgram = Vec::new();
            Msg::Ack { n: self.link.ev_done.load(Ordering::Relaxed) }.encode(&mut dgram);
            for (mark, m) in events.iter().take(MAX_REPEAT) {
                mark.encode(&mut dgram);
                m.encode(&mut dgram);
            }
            Msg::Pos { seq, x, y, heard }.encode(&mut dgram);
            let n = self.t.write_message(udp_nonce, &dgram, &mut out[8..]).ok()?;
            out[..8].copy_from_slice(&udp_nonce.to_le_bytes());
            udp_nonce += 1;
            // Ulaşmazsa sorun değil: konum TCP'den de gider.
            if !is_dropped(udp_nonce) {
                let _ = self.udp.send(&out[..8 + n]);
            }
            sent_at = Instant::now();

            let fast = self.link.recent(&self.link.acked);
            if tcp_seq != seq && (!fast || tcp_at.elapsed() >= TCP_POS_EVERY) {
                Msg::Pos { seq, x, y, heard }.encode(&mut plain);
                tcp_seq = seq;
            }
            if plain.is_empty() && tcp_at.elapsed() >= PING_EVERY {
                Msg::Ping.encode(&mut plain);
            }
            if !plain.is_empty() {
                let n = self.t.write_message(tcp_nonce, &plain, &mut out).ok()?;
                tcp_nonce += 1;
                write_frame(&mut self.s, &out[..n]).ok()?;
                tcp_at = Instant::now();
            }
            // Her turda tek parça: uzun yazı giderken fare ve tuşlar araya girebilir.
            if let Some((text, at)) = &mut clip {
                let end = (*at + CLIP_CHUNK).min(text.len());
                let flags = (end == text.len()) as u8 | (clip_start as u8) << 1;
                let mut f = vec![CLIP, flags];
                f.extend(&text[*at..end]);
                *at = end;
                let n = self.t.write_message(tcp_nonce, &f, &mut out).ok()?;
                tcp_nonce += 1;
                write_frame(&mut self.s, &out[..n]).ok()?;
                tcp_at = Instant::now();
                if flags & 1 != 0 {
                    clip = None;
                }
            }
        }
    }
}

/// `send_loop` ile gönderilen mesajları birleştirip verir. Mesaj hiçbir zaman boş değildir.
pub struct MsgReader {
    s: TcpStream,
    t: Arc<StatelessTransportState>,
    nonce: u64,
    plain: Vec<u8>,
}

impl MsgReader {
    pub fn new(s: TcpStream, t: Arc<StatelessTransportState>) -> Self {
        MsgReader { s, t, nonce: 0, plain: vec![0; 65535] }
    }

    pub fn next(&mut self) -> io::Result<Vec<u8>> {
        let mut msg = Vec::new();
        loop {
            let f = read_frame(&mut self.s)?;
            let n = self.t.read_message(self.nonce, &f, &mut self.plain).map_err(bad)?;
            self.nonce += 1;
            if n < 2 || msg.len() + n > MAX_MESSAGE {
                return Err(bad(t("bozuk çerçeve", "broken frame")));
            }
            msg.extend(&self.plain[1..n]);
            if self.plain[0] != 0 {
                return Ok(msg);
            }
        }
    }
}
/// Mesajları şifreleyip yollar; boşta kalınca bağlantıyı canlı tutar (tür 0).
pub fn send_loop(mut s: TcpStream, t: Arc<StatelessTransportState>, rx: Receiver<Vec<u8>>) -> Option<()> {
    let (mut nonce, mut out) = (0u64, vec![0u8; 65535]);
    let mut first = true;
    let r = (|| loop {
        let wait = if std::mem::take(&mut first) { Duration::ZERO } else { Duration::from_millis(800) };
        let m = match rx.recv_timeout(wait) {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => vec![0],
            Err(RecvTimeoutError::Disconnected) => return None,
        };
        let n = m.chunks(FRAG).count();
        for (i, c) in m.chunks(FRAG).enumerate() {
            let mut f = Vec::with_capacity(c.len() + 1);
            f.push((i + 1 == n) as u8);
            f.extend(c);
            let k = t.write_message(nonce, &f, &mut out).ok()?;
            nonce += 1;
            write_frame(&mut s, &out[..k]).ok()?;
        }
    })();
    let _ = s.shutdown(Shutdown::Both);
    r
}

impl Net {
    pub fn new(key: [u8; 32], log: Arc<dyn Fn(String) + Send + Sync>, on_event: OnEvent) -> Self {
        Net {
            current: Default::default(),
            next_id: Arc::new(AtomicU64::new(1)),
            active: Default::default(),
            clip: Default::default(),
            key,
            log,
            on_event,
            files: Default::default(),
            video: Default::default(),
        }
    }

    /// `run_client` / `run_server` öncesinde çağrılmalı.
    pub fn set_files(&self, f: OnFiles) {
        *self.files.lock().unwrap() = Some(f);
    }

    pub fn set_video(&self, f: OnFiles) {
        *self.video.lock().unwrap() = Some(f);
    }

    pub fn active_flag(&self) -> Arc<AtomicBool> {
        self.active.clone()
    }

    fn connected(&self, mut s: TcpStream, dial: Option<u8>) -> io::Result<()> {
        let (t, role) = handshake(&mut s, &self.key, dial)?;
        if role == ROLE_INPUT {
            return self.session(s, t);
        }
        let f = match role {
            ROLE_FILES => self.files.lock().unwrap().clone(),
            ROLE_VIDEO => self.video.lock().unwrap().clone(),
            _ => None,
        };
        match f {
            Some(f) => f(s, t),
            None => Err(bad(crate::lang::t("bilinmeyen bağlantı türü", "unknown connection type"))),
        }
    }

    pub fn send(&self, m: Msg) {
        if let Some(c) = &*self.current.lock().unwrap() {
            let _ = c.tx.send(m);
        }
    }

    pub fn send_clip(&self, s: &str) {
        *self.clip.lock().unwrap() = Some(s.to_string());
        self.send(Msg::ClipReady);
    }

    /// Fare geçişteyken Wi-Fi uyumasın diye paketler sıklaşır.
    pub fn set_active(&self, on: bool) {
        if self.active.swap(on, Ordering::Relaxed) == on {
            return;
        }
        self.send(Msg::Ping); // bekleyen yazıcıyı uyandır
        if let Some(c) = &*self.current.lock().unwrap() {
            let q = std::mem::take(&mut *c.link.quality.lock().unwrap());
            if !on && q.packets > 0 {
                (self.log)(tf!(
                    "kalite: {} paket, {} kayıp, {} takılma, en uzun ara {} ms",
                    "quality: {} packets, {} lost, {} stalls, longest gap {} ms",
                    q.packets, q.lost, q.stalls, q.worst.as_millis()
                ));
            }
        }
    }

    /// Yeni bir tıklama veya tuş uygulandıysa `true`.
    fn deliver(&self, link: &Link, msgs: Vec<Msg>) -> bool {
        // Kilit, iki kanaldan gelenlerin sırasını korur.
        let mut t = link.track.lock().unwrap();
        let give = |m| (self.on_event)(Event::Msg(link.id, m));
        let (mut mark, mut fresh) = (None, false);
        for m in msgs {
            match m {
                Msg::Pos { seq, x, y, .. } => {
                    if let Some(m) = t.step(seq, x, y) {
                        give(m);
                    }
                }
                Msg::Mark { n, seq, x, y } => mark = Some((n, seq, x, y)),
                Msg::Ack { n } => {
                    link.ev_acked.fetch_max(n, Ordering::Relaxed);
                }
                Msg::Ping | Msg::ClipReady | Msg::UdpPort { .. } => {}
                m => {
                    // Uygulanmış olan veya öncesi eksik olan atlanır; eksik olan yeniden gelir.
                    let Some((n, seq, x, y)) = mark.take().filter(|k| k.0 == t.ev + 1) else { continue };
                    t.ev = n;
                    link.ev_done.store(n, Ordering::Relaxed);
                    fresh = true;
                    if let Some(m) = t.step(seq, x, y) {
                        give(m);
                    }
                    give(m);
                }
            }
        }
        fresh
    }

    fn udp_reader(&self, udp: UdpSocket, t: Arc<StatelessTransportState>, link: Arc<Link>, tx: Sender<Msg>) {
        hurry();
        let _ = udp.set_read_timeout(Some(Duration::from_millis(500)));
        let (mut buf, mut plain) = ([0u8; 2048], [0u8; 2048]);
        let mut last = UDP_NONCE - 1;
        while link.alive.load(Ordering::Relaxed) {
            let n = match udp.recv(&mut buf) {
                Ok(n) if n > 8 => n,
                Ok(_) => continue,
                Err(e) => {
                    if e.kind() != io::ErrorKind::TimedOut && e.kind() != io::ErrorKind::WouldBlock {
                        thread::sleep(Duration::from_millis(20));
                    }
                    continue;
                }
            };
            let nonce = u64::from_le_bytes(buf[..8].try_into().unwrap());
            if nonce <= last || nonce == u64::MAX {
                continue; // eski veya tekrar
            }
            let Ok(n) = t.read_message(nonce, &buf[8..n], &mut plain) else { continue };
            let Some(msgs) = decode_all(&plain[..n]) else { continue };
            let lost = nonce - last - 1;
            last = nonce;
            link.got.store(link.ms(), Ordering::Relaxed);
            if self.active.load(Ordering::Relaxed) {
                let mut q = link.quality.lock().unwrap();
                if let Some(gap) = q.last.map(|l| l.elapsed()) {
                    q.lost += lost;
                    q.worst = q.worst.max(gap);
                    q.stalls += (gap > STALL) as u32;
                }
                q.last = Some(Instant::now());
                q.packets += 1;
            }
            if msgs.iter().any(|m| matches!(m, Msg::Pos { heard: true, .. })) {
                link.acked.store(link.ms(), Ordering::Relaxed);
            }
            if self.deliver(&link, msgs) {
                let _ = tx.send(Msg::Ping); // onay hemen gitsin, tekrar etmesin
            }
        }
    }

    /// Bağlantı bitene kadar bekler.
    fn session(&self, mut s: TcpStream, t: StatelessTransportState) -> io::Result<()> {
        let t = Arc::new(t);
        let link = Arc::new(Link {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            alive: AtomicBool::new(true),
            start: Instant::now(),
            got: AtomicU64::new(0),
            acked: AtomicU64::new(0),
            track: Default::default(),
            ev_acked: Default::default(),
            ev_done: Default::default(),
            quality: Default::default(),
        });
        let id = link.id;
        let udp = UdpSocket::bind((s.local_addr()?.ip(), 0))?;
        let (tx, rx) = channel();
        let w = Writer {
            s: s.try_clone()?,
            udp: udp.try_clone()?,
            t: t.clone(),
            link: link.clone(),
            active: self.active.clone(),
            clip: self.clip.clone(),
        };
        let _ = tx.send(Msg::UdpPort { port: udp.local_addr()?.port() });
        thread::spawn(move || w.run(rx));

        let r = self.read_loop(&mut s, &t, &link, udp, tx);
        link.alive.store(false, Ordering::Relaxed);
        let _ = s.shutdown(Shutdown::Both);
        let was_current = {
            let mut cur = self.current.lock().unwrap();
            let mine = cur.as_ref().is_some_and(|c| c.link.id == id);
            if mine {
                *cur = None;
            }
            mine
        };
        if was_current {
            (self.on_event)(Event::Down(id));
        }
        r
    }

    fn read_loop(
        &self,
        s: &mut TcpStream,
        t: &Arc<StatelessTransportState>,
        link: &Arc<Link>,
        udp: UdpSocket,
        tx: Sender<Msg>,
    ) -> io::Result<()> {
        let peer = s.peer_addr()?.ip();
        let mut udp = Some(udp);
        let ack = tx.clone();
        let mut tx = Some(tx);
        let mut nonce = 0u64;
        let mut plain = vec![0u8; 65535];
        let mut clip = Vec::new();
        loop {
            let f = read_frame(s)?;
            let n = t.read_message(nonce, &f, &mut plain).map_err(bad)?;
            nonce += 1;
            if n >= 2 && plain[0] == CLIP {
                if plain[1] & 2 != 0 {
                    clip.clear(); // yeni yazı, yarım kalan öncekinin yerine geçer
                }
                clip.extend(&plain[2..n]);
                if clip.len() > MAX_CLIP {
                    return Err(bad(crate::lang::t("pano yazısı çok uzun", "clipboard text too long")));
                }
                if plain[1] & 1 != 0 {
                    if let Ok(s) = String::from_utf8(std::mem::take(&mut clip)) {
                        (self.on_event)(Event::Clip(s));
                    }
                }
                continue;
            }
            let msgs = decode_all(&plain[..n]).ok_or_else(|| bad("bozuk mesaj"))?;
            // Karşı tarafın anahtarı bildiği ancak ilk şifreli çerçeveyle kesinleşir.
            if let Some(tx) = tx.take() {
                let new = Current { tx, stream: s.try_clone()?, link: link.clone() };
                if let Some(old) = self.current.lock().unwrap().replace(new) {
                    let _ = old.stream.shutdown(Shutdown::Both);
                }
                (self.on_event)(Event::Up(link.id));
            }
            for m in &msgs {
                if let Msg::UdpPort { port } = *m {
                    if let Some(u) = udp.take() {
                        if u.connect((peer, port)).is_ok() {
                            let (me, t, link, tx) = (self.clone(), t.clone(), link.clone(), ack.clone());
                            thread::spawn(move || me.udp_reader(u, t, link, tx));
                        }
                    }
                }
            }
            self.deliver(link, msgs);
        }
    }
    pub fn run_client(&self, addr: String, log: impl Fn(String) + Send + 'static) {
        if self.files.lock().unwrap().is_some() {
            self.dial(addr.clone(), ROLE_FILES, |_| {}); // hatayı asıl bağlantı bildirir
        }
        if self.video.lock().unwrap().is_some() {
            self.dial(addr.clone(), ROLE_VIDEO, |_| {});
        }
        self.dial(addr, ROLE_INPUT, log);
    }

    fn dial(&self, addr: String, role: u8, log: impl Fn(String) + Send + 'static) {
        let me = self.clone();
        thread::spawn(move || {
            let mut last = String::new();
            loop {
                let r = (|| {
                    let mut err = bad(t("adres bulunamadı", "address not found"));
                    for a in addr.to_socket_addrs()?.filter(|a| a.is_ipv4()) {
                        match TcpStream::connect_timeout(&a, Duration::from_secs(2)) {
                            Ok(s) => return me.connected(s, Some(role)),
                            Err(e) => err = e,
                        }
                    }
                    Err(err)
                })();
                if let Err(e) = r {
                    let e = e.to_string();
                    if e != last {
                        log(tf!("bağlantı: {e}", "connection: {e}"));
                        last = e;
                    }
                }
                thread::sleep(RETRY);
            }
        });
    }

    pub fn run_server(&self, l: TcpListener, log: impl Fn(String) + Send + Sync + 'static) {
        let me = self.clone();
        let log = Arc::new(log);
        let open = Arc::new(AtomicUsize::new(0));
        thread::spawn(move || {
            for s in l.incoming() {
                let Ok(s) = s else {
                    thread::sleep(RETRY);
                    continue;
                };
                if open.fetch_add(1, Ordering::SeqCst) >= MAX_PENDING {
                    open.fetch_sub(1, Ordering::SeqCst);
                    continue;
                }
                let (me, log, open) = (me.clone(), log.clone(), open.clone());
                thread::spawn(move || {
                    if let Err(e) = me.connected(s, None) {
                        log(tf!("bağlantı bitti: {e}", "connection ended: {e}"));
                    }
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
    }

    #[cfg(test)]
    fn cut(&self) {
        if let Some(c) = &*self.current.lock().unwrap() {
            let _ = c.stream.shutdown(Shutdown::Both);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make(key: u8) -> (Net, Receiver<Event>) {
        let (tx, rx) = channel();
        let tx = Mutex::new(tx);
        let net = Net::new([key; 32], Arc::new(|_| {}), Arc::new(move |e| {
            let _ = tx.lock().unwrap().send(e);
        }));
        (net, rx)
    }

    fn pair(k1: u8, k2: u8) -> ((Net, Receiver<Event>), (Net, Receiver<Event>)) {
        let (s, c) = (make(k1), make(k2));
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        s.0.run_server(l, |_| {});
        c.0.run_client(addr, |_| {});
        (s, c)
    }

    const W: Duration = Duration::from_secs(10);

    #[test]
    fn talks_and_recovers_after_cut() {
        let ((s, srx), (c, crx)) = pair(1, 1);
        assert!(matches!(srx.recv_timeout(W).unwrap(), Event::Up(_)));
        assert!(matches!(crx.recv_timeout(W).unwrap(), Event::Up(_)));
        let k = Msg::Key { vk: 1, scan: 2, ext: true, down: true };
        c.send(k);
        assert!(matches!(srx.recv_timeout(W).unwrap(), Event::Msg(_, m) if m == k));
        for _ in 0..3 {
            s.cut();
            assert!(matches!(srx.recv_timeout(W).unwrap(), Event::Down(_)));
            assert!(matches!(crx.recv_timeout(W).unwrap(), Event::Down(_)));
            assert!(matches!(srx.recv_timeout(W).unwrap(), Event::Up(_)));
            assert!(matches!(crx.recv_timeout(W).unwrap(), Event::Up(_)));
        }
        s.send(Msg::Release);
        assert!(matches!(crx.recv_timeout(W).unwrap(), Event::Msg(_, Msg::Release)));
    }

    #[test]
    fn moves_add_up_and_clicks_come_after_them() {
        let ((_s, srx), (c, crx)) = pair(4, 4);
        assert!(matches!(srx.recv_timeout(W).unwrap(), Event::Up(_)));
        assert!(matches!(crx.recv_timeout(W).unwrap(), Event::Up(_)));
        c.set_active(true);
        for i in 0..1500 {
            c.send(Msg::Move { dx: 2, dy: -1 });
            if i % 10 == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }
        c.send(Msg::Button { btn: 0, down: true });
        let (mut x, mut y, mut n) = (0, 0, 0);
        loop {
            match srx.recv_timeout(W).unwrap() {
                Event::Msg(_, Msg::Move { dx, dy }) => (x, y, n) = (x + dx, y + dy, n + 1),
                Event::Msg(_, Msg::Button { .. }) => break,
                e => panic!("{e:?}"),
            }
        }
        assert_eq!((x, y), (3000, -1500));
        assert!(n < 400, "hareketler birleşmeli: {n}");
        // Boştaki taraf onayı 250 ms'de bir yollar; biraz bekle.
        let link = c.current.lock().unwrap().as_ref().unwrap().link.clone();
        let ok = (0..150).any(|_| {
            thread::sleep(Duration::from_millis(20));
            link.recent(&link.acked)
        });
        assert!(ok, "hızlı kanal çalışmalı");
    }

    /// Hızlı paketlerin beşte biri kaybolurken de her tuş bir kez ve sırayla uygulanır.
    #[test]
    fn keys_arrive_once_and_in_order_on_a_bad_network() {
        TEST_LOSS.store(200, Ordering::Relaxed);
        let ((_s, srx), (c, crx)) = pair(9, 9);
        assert!(matches!(srx.recv_timeout(W).unwrap(), Event::Up(_)));
        assert!(matches!(crx.recv_timeout(W).unwrap(), Event::Up(_)));
        for i in 0..400u16 {
            c.send(Msg::Key { vk: i, scan: 1, ext: false, down: i % 2 == 0 });
            if i % 5 == 0 {
                thread::sleep(Duration::from_millis(2));
            }
        }
        for i in 0..400u16 {
            assert!(matches!(srx.recv_timeout(W).unwrap(), Event::Msg(_, Msg::Key { vk, .. }) if vk == i));
        }
        assert!(srx.recv_timeout(Duration::from_millis(300)).is_err(), "tekrar uygulandı");
        let link = c.current.lock().unwrap().as_ref().unwrap().link.clone();
        assert_eq!(link.ev_acked.load(Ordering::Relaxed), 400);
        TEST_LOSS.store(0, Ordering::Relaxed);
    }

    #[test]
    fn clipboard_text_arrives_whole() {
        let ((s, srx), (c, crx)) = pair(6, 6);
        assert!(matches!(srx.recv_timeout(W).unwrap(), Event::Up(_)));
        assert!(matches!(crx.recv_timeout(W).unwrap(), Event::Up(_)));
        let long = "ğüşıöç😀".repeat(50_000);
        c.send_clip("kısa");
        assert_eq!(srx.recv_timeout(W).unwrap(), Event::Clip("kısa".into()));
        c.send_clip(&long);
        assert_eq!(srx.recv_timeout(W).unwrap(), Event::Clip(long.clone()));
        s.send_clip(&long);
        assert_eq!(crx.recv_timeout(W).unwrap(), Event::Clip(long));
    }

    #[test]
    fn lost_and_late_packets_do_not_lose_motion() {
        let mut t = Track::default();
        assert_eq!(t.step(1, 5, 5), Some(Msg::Move { dx: 5, dy: 5 }));
        assert_eq!(t.step(4, 20, 0), Some(Msg::Move { dx: 15, dy: -5 }));
        assert_eq!(t.step(3, 15, 1), None);
        assert_eq!(t.step(4, 20, 0), None);
    }

    #[test]
    fn stays_up_while_idle() {
        let ((_s, srx), (_c, crx)) = pair(3, 3);
        assert!(matches!(srx.recv_timeout(W).unwrap(), Event::Up(_)));
        assert!(matches!(crx.recv_timeout(W).unwrap(), Event::Up(_)));
        assert!(srx.recv_timeout(DEAD_AFTER + Duration::from_secs(1)).is_err());
    }

    #[test]
    fn wrong_key_is_refused() {
        let ((_s, srx), (_c, crx)) = pair(1, 2);
        assert!(srx.recv_timeout(Duration::from_secs(2)).is_err());
        assert!(crx.try_recv().is_err());
    }
}
