//! Görüntü ve ses için hızlı kanal (şifreli UDP). Kaybolan paket arkasındakileri
//! bekletmez: önce yedeklerden tamamlanır, yetmezse yalnızca eksik parça yeniden istenir.

use crate::fec::{parity, repair, BLOCK};
use crate::net::{is_dropped, UDP_NONCE};
use crate::viewer::View;
use snow::StatelessTransportState;
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Bir paketteki görüntü verisi; Wi-Fi ve kabloda bölünmeden gider.
const SHARD: usize = 1160;
const HEAD: usize = 21;
/// Yeniden istenebilsin diye saklanan kare sayısı.
const KEEP: usize = 6;
/// Bu kadar paketten sonra kısa ara: ağdaki kuyruklar taşmasın.
const BURST: usize = 32;

pub struct Wire {
    udp: UdpSocket,
    t: Arc<StatelessTransportState>,
    nonce: AtomicU64,
    start: Instant,
    /// Karşıdan paket alınan / karşının bizi duyduğunu bildirdiği son an (ms, 0: hiç).
    got: AtomicU64,
    heard: AtomicU64,
    pub alive: AtomicBool,
    count: AtomicU64,
    top: AtomicU64,
}

impl Wire {
    pub fn new(ip: std::net::IpAddr, t: Arc<StatelessTransportState>) -> io::Result<Arc<Wire>> {
        let udp = UdpSocket::bind((ip, 0))?;
        big_buffer(&udp);
        udp.set_read_timeout(Some(Duration::from_millis(500)))?;
        Ok(Arc::new(Wire {
            udp,
            t,
            nonce: AtomicU64::new(UDP_NONCE),
            start: Instant::now(),
            got: AtomicU64::new(0),
            heard: AtomicU64::new(0),
            alive: AtomicBool::new(true),
            count: AtomicU64::new(0),
            top: AtomicU64::new(UDP_NONCE - 1),
        }))
    }

    pub fn port(&self) -> u16 {
        self.udp.local_addr().map_or(0, |a| a.port())
    }

    fn ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64 + 1
    }

    fn recent(&self, a: &AtomicU64) -> bool {
        let v = a.load(Ordering::Relaxed);
        v != 0 && self.ms().saturating_sub(v) < 1000
    }

    /// İki yönde de çalışıyor mu? Değilse görüntü asıl bağlantıdan gider.
    pub fn works(&self) -> bool {
        self.recent(&self.got) && self.recent(&self.heard)
    }

    pub fn send(&self, kind: u8, parts: &[&[u8]]) {
        let mut m = vec![kind, self.recent(&self.got) as u8];
        parts.iter().for_each(|p| m.extend(*p));
        let n = self.nonce.fetch_add(1, Ordering::Relaxed);
        let mut out = [0u8; 1500];
        out[..8].copy_from_slice(&n.to_le_bytes());
        if let Ok(k) = self.t.write_message(n, &m, &mut out[8..]) {
            if !is_dropped(n) {
                let _ = self.udp.send(&out[..8 + k]);
            }
        }
    }

    /// Karşının portu öğrenilince dinlemeye başlar. `on`: (tür, içerik).
    pub fn open(self: &Arc<Self>, peer: SocketAddr, on: impl Fn(u8, &[u8]) + Send + 'static) {
        if self.udp.connect(peer).is_err() {
            return;
        }
        let me = self.clone();
        thread::spawn(move || {
            while me.alive.load(Ordering::Relaxed) {
                me.send(0, &[]); // duyulduğumuzu öğrenmek ve bildirmek için
                thread::sleep(Duration::from_millis(if me.works() { 250 } else { 40 }));
            }
        });
        let me = self.clone();
        thread::spawn(move || {
            let (mut buf, mut plain) = ([0u8; 2048], [0u8; 2048]);
            while me.alive.load(Ordering::Relaxed) {
                let n = match me.udp.recv(&mut buf) {
                    Ok(n) if n > 8 => n,
                    Ok(_) => continue,
                    Err(e) => {
                        if !matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) {
                            thread::sleep(Duration::from_millis(10));
                        }
                        continue;
                    }
                };
                let nonce = u64::from_le_bytes(buf[..8].try_into().unwrap());
                if !(UDP_NONCE..u64::MAX).contains(&nonce) {
                    continue;
                }
                let Ok(n) = me.t.read_message(nonce, &buf[8..n], &mut plain) else { continue };
                if n < 2 {
                    continue;
                }
                me.got.store(me.ms(), Ordering::Relaxed);
                if plain[1] != 0 {
                    me.heard.store(me.ms(), Ordering::Relaxed);
                }
                me.count.fetch_add(1, Ordering::Relaxed);
                me.top.fetch_max(nonce, Ordering::Relaxed);
                if plain[0] != 0 {
                    on(plain[0], &plain[2..n]);
                }
            }
        });
    }

    /// Şimdiye kadar (alınan paket, karşının gönderdiği paket).
    pub fn counts(&self) -> (u64, u64) {
        (self.count.load(Ordering::Relaxed), self.top.load(Ordering::Relaxed) + 1 - UDP_NONCE)
    }
}

fn big_buffer(s: &UdpSocket) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::*;
    let n = 2_000_000i32;
    for o in [SO_RCVBUF, SO_SNDBUF] {
        unsafe { setsockopt(s.as_raw_socket() as usize, SOL_SOCKET, o, &n as *const i32 as *const u8, 4) };
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Meta {
    /// Hangi gösterime ait; eski gösterimin geciken paketleri karışmasın.
    pub stream: u8,
    pub id: u32,
    pub len: u32,
    pub size: (u16, u16),
    pub canvas: (u16, u16),
    pub key: bool,
    /// Her gruptaki yedek sayısı.
    pub spare: u8,
}

impl Meta {
    fn write(&self, index: u16) -> [u8; HEAD] {
        let mut h = [0; HEAD];
        h[0] = self.stream;
        h[1..5].copy_from_slice(&self.id.to_le_bytes());
        h[5..9].copy_from_slice(&self.len.to_le_bytes());
        for (i, v) in [self.size.0, self.size.1, self.canvas.0, self.canvas.1].iter().enumerate() {
            h[9 + i * 2..11 + i * 2].copy_from_slice(&v.to_le_bytes());
        }
        h[17] = self.key as u8;
        h[18] = self.spare;
        h[19..21].copy_from_slice(&index.to_le_bytes());
        h
    }

    fn read(b: &[u8]) -> Option<(Meta, usize)> {
        let u16_ = |i: usize| Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?));
        let u32_ = |i: usize| Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?));
        let m = Meta {
            stream: *b.first()?,
            id: u32_(1)?,
            len: u32_(5)?,
            size: (u16_(9)?, u16_(11)?),
            canvas: (u16_(13)?, u16_(15)?),
            key: *b.get(17)? != 0,
            spare: *b.get(18)?,
        };
        let ok = m.len > 0 && m.len < 16 << 20 && m.spare as usize <= BLOCK;
        ok.then_some((m, u16_(19)? as usize))
    }

    fn shards(&self) -> usize {
        (self.len as usize).div_ceil(SHARD)
    }
}

/// Kareyi parçalara böler, sonuna yedekleri ekler. Her parça tek pakettir.
fn split(m: &Meta, data: &[u8]) -> Vec<Vec<u8>> {
    let mut full: Vec<Vec<u8>> = data.chunks(SHARD).map(|c| c.to_vec()).collect();
    full.last_mut().unwrap().resize(SHARD, 0);
    let mut spare = vec![];
    for g in full.chunks(BLOCK) {
        let refs: Vec<&[u8]> = g.iter().map(|v| &v[..]).collect();
        spare.extend(parity(&refs, m.spare as usize));
    }
    full.into_iter()
        .chain(spare)
        .enumerate()
        .map(|(i, d)| [&m.write(i as u16)[..], &d].concat())
        .collect()
}

/// Son gönderilen kareler.
#[derive(Default)]
pub struct Sent(Mutex<VecDeque<(u8, u32, Vec<Vec<u8>>)>>);

impl Sent {
    pub fn frame(&self, w: &Wire, kind: u8, m: &Meta, data: &[u8]) {
        let all = split(m, data);
        let mut q = self.0.lock().unwrap();
        q.push_back((m.stream, m.id, all.clone()));
        if q.iter().filter(|f| f.0 == m.stream).count() > KEEP {
            if let Some(i) = q.iter().position(|f| f.0 == m.stream) {
                q.remove(i);
            }
        }
        drop(q);
        for (i, p) in all.iter().enumerate() {
            if i > 0 && i % BURST == 0 {
                thread::sleep(Duration::from_micros(500));
            }
            w.send(kind, &[p]);
        }
    }

    /// Biten gösterimin karelerini bırakır.
    pub fn forget(&self, stream: u8) {
        self.0.lock().unwrap().retain(|f| f.0 != stream);
    }

    /// `b`: [gösterim, kare no, eksik parçalar...]; liste boşsa karenin tamamı.
    pub fn again(&self, w: &Wire, kind: u8, b: &[u8]) {
        let Some(id) = b.get(1..5).map(|v| u32::from_le_bytes(v.try_into().unwrap())) else { return };
        let q = self.0.lock().unwrap();
        let Some((_, _, all)) = q.iter().find(|f| f.0 == b[0] && f.1 == id) else { return };
        if b.len() == 5 {
            all.iter().for_each(|p| w.send(kind, &[p]));
        }
        for i in b[5..].chunks_exact(2) {
            if let Some(p) = all.get(u16::from_le_bytes([i[0], i[1]]) as usize) {
                w.send(kind, &[p]);
            }
        }
    }
}

struct Part {
    meta: Meta,
    data: Vec<Option<Vec<u8>>>,
    /// Grup başına gelen yedekler.
    spare: Vec<Vec<(usize, Vec<u8>)>>,
    at: Instant,
}

/// Parçalardan kareleri sırayla kurar.
pub struct Assembler {
    stream: u8,
    /// Sıradaki kare.
    next: u32,
    parts: BTreeMap<u32, Part>,
    ready: BTreeMap<u32, View>,
    /// Sıradaki karenin ilk beklendiği ve son istendiği an.
    waiting: Option<Instant>,
    asked: Option<Instant>,
    /// Kare tamamlanamadı; baştan başlayan (anahtar) kare bekleniyor.
    need_key: bool,
    pub repaired: u32,
}

#[derive(Debug, PartialEq)]
pub enum Need {
    Nothing,
    /// `Sent::again` içeriği.
    Again(Vec<u8>),
    Key,
}

impl Assembler {
    pub fn new(stream: u8) -> Assembler {
        Assembler {
            stream,
            next: 1,
            parts: BTreeMap::new(),
            ready: BTreeMap::new(),
            waiting: None,
            asked: None,
            need_key: false,
            repaired: 0,
        }
    }

    /// Gösterilmeye hazır olan kareler, sırayla.
    fn take(&mut self) -> Vec<View> {
        if self.need_key {
            let Some(k) = self.ready.iter().find(|f| f.1.key).map(|f| *f.0) else { return vec![] };
            self.next = k;
            self.need_key = false;
        }
        let mut out = vec![];
        while let Some(v) = self.ready.remove(&self.next) {
            out.push(v);
            self.next += 1;
            (self.waiting, self.asked) = (None, None);
        }
        let n = self.next;
        self.parts.retain(|id, _| *id >= n);
        self.ready.retain(|id, _| *id >= n);
        out
    }

    /// Asıl bağlantıdan bütün gelen kare.
    pub fn whole(&mut self, stream: u8, v: View) -> Vec<View> {
        if stream == self.stream && v.id >= self.next {
            self.parts.remove(&v.id);
            self.ready.insert(v.id, v);
        }
        self.take()
    }

    pub fn shard(&mut self, b: &[u8]) -> Vec<View> {
        let Some((m, i)) = Meta::read(b) else { return vec![] };
        let far = m.id > self.next.saturating_add(64) && !self.need_key;
        if m.stream != self.stream || m.id < self.next || far || self.ready.contains_key(&m.id) || b.len() != HEAD + SHARD {
            return vec![];
        }
        let n = m.shards();
        let groups = n.div_ceil(BLOCK);
        let p = self.parts.entry(m.id).or_insert_with(|| Part {
            meta: m,
            data: vec![None; n],
            spare: vec![vec![]; groups],
            at: Instant::now(),
        });
        if p.meta != m {
            return vec![];
        }
        p.at = Instant::now();
        let d = b[HEAD..].to_vec();
        let g = if i < n {
            p.data[i] = Some(d);
            i / BLOCK
        } else {
            let (g, k) = ((i - n) / (m.spare as usize).max(1), (i - n) % (m.spare as usize).max(1));
            if g >= groups || p.spare[g].iter().any(|s| s.0 == k) {
                return vec![];
            }
            p.spare[g].push((k, d));
            g
        };
        let end = ((g + 1) * BLOCK).min(n);
        let block = &mut p.data[g * BLOCK..end];
        let gone = block.iter().filter(|d| d.is_none()).count();
        if gone > 0 && gone <= p.spare[g].len() && repair(block, &p.spare[g]) {
            self.repaired += gone as u32;
        }
        if p.data.iter().any(|d| d.is_none()) {
            return vec![];
        }
        let p = self.parts.remove(&m.id).unwrap();
        let mut data: Vec<u8> = Vec::with_capacity(n * SHARD);
        p.data.into_iter().flatten().for_each(|d| data.extend(d));
        data.truncate(m.len as usize);
        let two = |a: (u16, u16)| (a.0 as u32, a.1 as u32);
        let v = View { id: m.id, size: two(m.size), canvas: two(m.canvas), key: m.key, data, got: Instant::now() };
        self.ready.insert(m.id, v);
        self.take()
    }

    /// Düzenli bakım: eksik kalan bir şey istenmeli mi?
    pub fn need(&mut self, now: Instant) -> Need {
        let later = self.parts.keys().chain(self.ready.keys()).any(|id| *id > self.next);
        let part = self.parts.get(&self.next);
        if self.need_key {
            // İstek de kaybolabilir; anahtar gelene kadar tekrarla.
            if self.asked.is_none_or(|a| now - a > Duration::from_millis(60)) {
                self.asked = Some(now);
                return Need::Key;
            }
            return Need::Nothing;
        }
        if part.is_none() && !later {
            return Need::Nothing;
        }
        let since = *self.waiting.get_or_insert(now);
        if now - since > Duration::from_millis(120) {
            self.need_key = true;
            self.asked = Some(now);
            return Need::Key;
        }
        // Parçalar hâlâ geliyorsa bekle; arkadan başka kare geldiyse kayıp kesindir.
        let quiet = part.is_none_or(|p| now.saturating_duration_since(p.at) > Duration::from_millis(3));
        if !(quiet || later) || self.asked.is_some_and(|a| now - a < Duration::from_millis(12)) {
            return Need::Nothing;
        }
        self.asked = Some(now);
        let mut m = vec![self.stream];
        m.extend(self.next.to_le_bytes());
        if let Some(p) = part {
            for (i, _) in p.data.iter().enumerate().filter(|d| d.1.is_none()).take(500) {
                m.extend((i as u16).to_le_bytes());
            }
        }
        Need::Again(m)
    }
}

/// Görüntü kalitesini ağa göre ayarlar.
pub struct Rate {
    pub bps: f32,
    base: f32,
    at: Instant,
}

pub const RATE_START: f32 = 25e6;
const RATE_MIN: f32 = 1.5e6;
const RATE_MAX: f32 = 40e6;

impl Rate {
    pub fn new() -> Rate {
        Rate { bps: RATE_START, base: f32::MAX, at: Instant::now() }
    }

    /// `loss`: 0..1, `rtt`: ms. Hız değiştiyse `true`.
    pub fn update(&mut self, now: Instant, loss: f32, rtt: f32) -> bool {
        if now - self.at < Duration::from_millis(500) || rtt <= 0.0 {
            return false;
        }
        self.at = now;
        self.base = self.base.min(rtt).max(1.0);
        let old = self.bps;
        if loss > 0.05 || rtt > self.base + 25.0 {
            self.bps = (self.bps * 0.7).max(RATE_MIN);
        } else if loss < 0.02 {
            self.bps = (self.bps * 1.06).min(RATE_MAX);
        }
        self.base *= 1.002; // ağ kalıcı değişirse yavaşça uyum sağla
        self.bps != old
    }
}

/// Pencerenin boyutuna yetecek hız; küçük pencere ağı boşuna doldurup gecikme yapmasın.
pub fn enough(size: (u32, u32), bps: f32) -> u32 {
    let want = (size.0 * size.1) as f32 * 20.0;
    bps.min(want.max(4e6)) as u32
}

/// `data` parçalı bir gruba kayıp oranına göre yedek sayısı.
pub fn spares(loss: f32, len: usize) -> u8 {
    let k = len.div_ceil(SHARD).min(BLOCK) as f32;
    (k * (0.02 + loss * 2.0) + if loss > 0.002 { 1.0 } else { 0.0 }).ceil().clamp(1.0, 32.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(id: u32, len: usize, spare: u8) -> Meta {
        Meta { stream: 3, id, len: len as u32, size: (800, 600), canvas: (1024, 768), key: id == 1, spare }
    }
    fn body(id: u32, n: usize) -> Vec<u8> {
        (0..n).map(|i| (i as u32 * 31 + id * 7) as u8).collect()
    }

    #[test]
    fn frames_survive_loss_and_reordering() {
        let mut a = Assembler::new(3);
        let mut out = vec![];
        for id in 1..=20u32 {
            let d = body(id, 5_000 + id as usize * 9_000);
            let mut p = split(&meta(id, d.len(), 6), &d);
            p.reverse();
            // Her gruptan birkaç parça kayıp.
            for (i, s) in p.iter().enumerate() {
                if i % 17 != 3 {
                    out.extend(a.shard(s));
                }
            }
        }
        assert_eq!(out.len(), 20);
        for (i, v) in out.iter().enumerate() {
            assert_eq!((v.id, v.size, v.canvas), (i as u32 + 1, (800, 600), (1024, 768)));
            assert!(v.data == body(v.id, v.data.len()));
        }
        assert!(a.repaired > 0);
        assert_eq!(a.need(Instant::now()), Need::Nothing);
    }

    #[test]
    fn asks_only_for_the_missing_piece_then_for_a_fresh_start() {
        let mut a = Assembler::new(3);
        let d = body(1, 4000);
        let p = split(&meta(1, d.len(), 1), &d); // 4 veri + 1 yedek
        for i in [0, 2] {
            assert!(a.shard(&p[i]).is_empty());
        }
        let t = Instant::now() + Duration::from_millis(5);
        assert_eq!(a.need(t), Need::Again(vec![3, 1, 0, 0, 0, 1, 0, 3, 0]));
        assert_eq!(a.need(t), Need::Nothing, "hemen yeniden istemez");
        assert!(a.shard(&p[1]).is_empty());
        assert_eq!(a.shard(&p[3]).len(), 1);

        // 2 hiç gelmedi, 3 geldi: 2'nin tamamı istenir; olmazsa anahtar kare.
        let p3 = split(&meta(3, d.len(), 1), &d);
        p3.iter().for_each(|s| assert!(a.shard(s).is_empty()));
        assert_eq!(a.need(t), Need::Again(vec![3, 2, 0, 0, 0]));
        assert_eq!(a.need(t + Duration::from_millis(200)), Need::Key);
        let k = Meta { key: true, ..meta(9, d.len(), 1) };
        let got: Vec<View> = split(&k, &d).iter().flat_map(|s| a.shard(s)).collect();
        assert_eq!((got.len(), got[0].id), (1, 9));
        assert_eq!(a.need(t + Duration::from_millis(300)), Need::Nothing);
    }

    #[test]
    fn old_streams_and_garbage_are_ignored() {
        let mut a = Assembler::new(4);
        let d = body(1, 100);
        assert!(split(&meta(1, 100, 1), &d).iter().all(|s| a.shard(s).is_empty()));
        assert!(a.shard(&[4, 0, 0]).is_empty());
        assert!(a.parts.is_empty());
    }

    #[test]
    fn quality_follows_the_network() {
        let (mut r, mut t) = (Rate::new(), Instant::now());
        let mut run = |r: &mut Rate, n, loss, rtt| {
            for _ in 0..n {
                t += Duration::from_millis(600);
                r.update(t, loss, rtt);
            }
        };
        run(&mut r, 20, 0.0, 3.0);
        assert_eq!(r.bps, RATE_MAX);
        run(&mut r, 4, 0.10, 3.0);
        assert!(r.bps < 11e6);
        run(&mut r, 30, 0.0, 3.0);
        run(&mut r, 3, 0.0, 60.0);
        assert!(r.bps < 15e6, "kuyruk uzayınca da yavaşlamalı");
        assert_eq!(enough((1920, 1080), 25e6), 25_000_000);
        assert!((9_000_000..11_000_000).contains(&enough((876, 564), 25e6)));
        assert!(spares(0.0, 50_000) <= 2 && spares(0.1, 50_000) >= 9);
    }
}
