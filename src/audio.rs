//! Taşınan programın sesi: yalnızca o program yakalanır, kaynakta kısılır, öbür PC'de çalınır.
//! Sıkıştırma yoktur (1,5 Mbps): 5 ms'lik parçalar bekletilmeden gider.

use crate::log;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{implement, Interface, Result, GUID, PROPVARIANT, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows_sys::Win32::System::Diagnostics::ToolHelp::*;

pub const RATE: u32 = 48_000;
/// Bir paketteki örnek sayısı (5 ms) ve bayt boyu.
pub const CHUNK: usize = 240;
pub const BYTES: usize = CHUNK * 4;
/// Çalmadan önce biriktirilen ses; ağdaki küçük dalgalanmaları örter.
const AHEAD: usize = 6;
const MOST: usize = 20;

/// Kaynakta duyulmaz ama yakalamada kayıpsız geri yükseltilir (ses yolu ondalıklıdır).
const QUIET: f32 = 0.0001;

fn format(float: bool) -> WAVEFORMATEX {
    let n = if float { 4 } else { 2 };
    WAVEFORMATEX {
        wFormatTag: if float { 3 } else { 1 },
        nChannels: 2,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 2 * n,
        nBlockAlign: 2 * n as u16,
        wBitsPerSample: 8 * n as u16,
        cbSize: 0,
    }
}

const STREAM: u32 =
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

struct Event(HANDLE);

impl Event {
    fn new() -> Result<Event> {
        Ok(Event(unsafe { CreateEventW(None, false, false, None)? }))
    }
    fn wait(&self, ms: u32) {
        unsafe { WaitForSingleObject(self.0, ms) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Done(SyncSender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Done_Impl {
    fn ActivateCompleted(&self, _: Option<&IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        let _ = self.0.try_send(());
        Ok(())
    }
}

/// PROPVARIANT'ın VT_BLOB biçimi.
#[repr(C)]
struct Blob {
    vt: u16,
    pad: [u16; 3],
    size: u32,
    data: *const AUDIOCLIENT_ACTIVATION_PARAMS,
}

/// Yalnızca bu programın ve alt süreçlerinin sesini veren istemci.
fn only(pid: u32) -> Result<IAudioClient> {
    unsafe {
        let mut p = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            ..Default::default()
        };
        p.Anonymous.ProcessLoopbackParams = AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
            TargetProcessId: pid,
            ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
        };
        let b = Blob { vt: 65, pad: [0; 3], size: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32, data: &p };
        let (tx, rx) = sync_channel(1);
        let done: IActivateAudioInterfaceCompletionHandler = Done(tx).into();
        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&b as *const Blob as *const PROPVARIANT),
            &done,
        )?;
        let _ = rx.recv_timeout(Duration::from_secs(3));
        let (mut hr, mut out) = (windows::core::HRESULT(0), None);
        op.GetActivateResult(&mut hr, &mut out)?;
        hr.ok()?;
        out.ok_or_else(windows::core::Error::empty)?.cast()
    }
}

/// `stop` olana kadar sesi (48 kHz, iki kanal, ondalıklı) verir. Program susuyorsa hiç çağırmaz.
fn capture(pid: u32, stop: &AtomicBool, mut on: impl FnMut(&[f32])) -> Result<()> {
    unsafe {
        let c = only(pid)?;
        let ev = Event::new()?;
        c.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | STREAM, 200_000, 0, &format(true), None)?;
        c.SetEventHandle(ev.0)?;
        let cap: IAudioCaptureClient = c.GetService()?;
        c.Start()?;
        while !stop.load(Ordering::Relaxed) {
            ev.wait(100);
            while cap.GetNextPacketSize()? > 0 {
                let (mut p, mut n, mut f) = (std::ptr::null_mut(), 0, 0);
                cap.GetBuffer(&mut p, &mut n, &mut f, None, None)?;
                if f & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 && !p.is_null() {
                    on(std::slice::from_raw_parts(p as *const f32, n as usize * 2));
                }
                cap.ReleaseBuffer(n)?;
            }
        }
        c.Stop()
    }
}

fn born(pid: u32) -> Option<u64> {
    use windows_sys::Win32::{Foundation::*, System::Threading::*};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut t: [FILETIME; 4] = std::mem::zeroed();
        let [a, b, c, d] = &mut t;
        let ok = GetProcessTimes(h, a, b, c, d);
        CloseHandle(h);
        (ok != 0).then(|| (t[0].dwHighDateTime as u64) << 32 | t[0].dwLowDateTime as u64)
    }
}

/// Sürecin kendisi ve bütün alt süreçleri.
fn tree(root: u32) -> HashSet<u32> {
    let mut all = vec![];
    unsafe {
        let s = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(s, &mut e);
        while ok != 0 {
            all.push((e.th32ProcessID, e.th32ParentProcessID));
            ok = Process32NextW(s, &mut e);
        }
        windows_sys::Win32::Foundation::CloseHandle(s);
    }
    // Kapanmış bir programın numarası yeniden verilmiş olabilir: çocuk, anasından sonra başlar.
    let real = |child: u32, parent: u32| match (born(child), born(parent)) {
        (Some(c), Some(p)) => c >= p,
        _ => true,
    };
    let mut set = HashSet::from([root]);
    loop {
        let n = set.len();
        for (p, parent) in &all {
            if *p != 0 && set.contains(parent) && !set.contains(p) && real(*p, *parent) {
                set.insert(*p);
            }
        }
        if set.len() == n {
            return set;
        }
    }
}

fn devices() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

/// Bütün ses çıkışlarındaki program sesleri: (süreç, kimlik, ses ayarı).
fn sessions() -> Result<Vec<(u32, String, ISimpleAudioVolume)>> {
    let mut out = vec![];
    unsafe {
        let all = devices()?.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        for i in 0..all.GetCount()? {
            let Ok(m) = all.Item(i)?.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
            let list = m.GetSessionEnumerator()?;
            for k in 0..list.GetCount()? {
                let s: IAudioSessionControl2 = list.GetSession(k)?.cast()?;
                let id: PWSTR = s.GetSessionIdentifier()?;
                let name = id.to_string().unwrap_or_default();
                CoTaskMemFree(Some(id.0 as *const _));
                out.push((s.GetProcessId()?, name, s.cast()?));
            }
        }
    }
    Ok(out)
}

const NOBODY: *const GUID = std::ptr::null();

fn note() -> std::path::PathBuf {
    crate::dir().join("yanyana.ses")
}

/// Kaynakta kısılan programlar (kimlik ve eski düzey). Windows bu ayarı program kapansa da
/// sakladığı için dosyaya yazılır; program yeniden açılınca veya biz çöküp açılınca geri alınır.
#[derive(Default)]
struct Hush {
    levels: HashMap<String, f32>,
    /// Şu an sesi aktarılan programlar.
    roots: Vec<u32>,
}

static HUSH: Mutex<Option<Hush>> = Mutex::new(None);

fn save(v: &HashMap<String, f32>) {
    if v.is_empty() {
        let _ = std::fs::remove_file(note());
    } else {
        let _ = std::fs::write(note(), v.iter().map(|(k, v)| format!("{v} {k}\n")).collect::<String>());
    }
}

/// Aktarılan programları kısar, artık aktarılmayanı eski düzeyine getirir. `who` programının
/// kullanıcı tarafından ayarlanmış düzeyini verir (hiç sesi yoksa `None`).
fn sweep(h: &mut Hush, who: u32) -> Result<Option<f32>> {
    let ours = |v: f32| (v - QUIET).abs() < QUIET * 0.01;
    let pids: Vec<(u32, HashSet<u32>)> = h.roots.iter().map(|r| (*r, tree(*r))).collect();
    let (mut level, mut back, mut inside) = (None::<f32>, vec![], HashSet::new());
    for (pid, id, v) in sessions()? {
        unsafe {
            let now = v.GetMasterVolume()?;
            if pids.iter().any(|p| p.1.contains(&pid)) {
                if !h.levels.contains_key(&id) {
                    if v.GetMute()?.as_bool() || (now <= QUIET && !ours(now)) {
                        continue; // zaten sessiz
                    }
                    h.levels.insert(id.clone(), if ours(now) { 1.0 } else { now });
                    save(&h.levels);
                }
                if !ours(now) {
                    v.SetMasterVolume(QUIET, NOBODY)?;
                }
                if pids.iter().any(|p| p.0 == who && p.1.contains(&pid)) {
                    level = Some(level.unwrap_or(0.0).max(h.levels[&id]));
                }
                inside.insert(id);
            } else if let Some(old) = h.levels.get(&id) {
                if ours(now) {
                    v.SetMasterVolume(*old, NOBODY)?;
                }
                back.push(id);
            }
        }
    }
    let n = h.levels.len();
    back.iter().filter(|id| !inside.contains(*id)).for_each(|id| {
        h.levels.remove(id);
    });
    if h.levels.len() != n {
        save(&h.levels);
    }
    Ok(level)
}

fn with_hush<R>(f: impl FnOnce(&mut Hush) -> R) -> R {
    f(HUSH.lock().unwrap().get_or_insert_with(Default::default))
}

fn com() {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

/// Program açılırken: önceki çalışmadan kısık kalan sesler geri alınır.
/// Kapatılan programların ayarı da, yeniden açıldıklarında düzelsin diye izlenir.
pub fn start() {
    if let Ok(t) = std::fs::read_to_string(note()) {
        let v = t.lines().filter_map(|l| l.split_once(' '));
        let v = v.filter_map(|(v, id)| Some((id.to_string(), v.parse::<f32>().ok()?.clamp(0.0, 1.0))));
        with_hush(|h| h.levels.extend(v));
    }
    thread::spawn(|| {
        com();
        loop {
            with_hush(|h| {
                if h.roots.is_empty() && !h.levels.is_empty() {
                    let _ = sweep(h, 0);
                }
            });
            thread::sleep(Duration::from_secs(2));
        }
    });
}

/// Program kapanırken: hiçbir ses kısık kalmasın.
pub fn stop() {
    let _ = thread::spawn(|| {
        com();
        with_hush(|h| {
            h.roots.clear();
            let _ = sweep(h, 0);
        });
    })
    .join();
}

/// Kısılmış sesi geri yükseltir. Araya kısılmamış ses karıştıysa olduğu gibi bırakır:
/// yoksa hoparlörden çok yüksek bir patlama çıkardı.
fn restore(x: &[f32], gain: f32) -> f32 {
    let top = x.iter().fold(0.0f32, |a, v| a.max(v.abs()));
    if top * gain > 1.5 { 1.0 } else { gain }
}

/// Programın sesini yakalayıp paket paket verir; bırakılınca program sesi eski haline döner.
pub struct Source {
    stop: Arc<AtomicBool>,
    work: Vec<thread::JoinHandle<()>>,
}

impl Source {
    /// `send`: (sıra, 5 ms'lik ses). Aynı programın sesi zaten gidiyorsa `None`: iki penceresi
    /// birden taşınınca ses iki kez çalınmasın.
    pub fn new(pid: u32, send: impl Fn(u32, &[u8]) + Send + 'static) -> Option<Source> {
        {
            let mut h = HUSH.try_lock().ok()?;
            let h = h.get_or_insert_with(Default::default);
            if h.roots.contains(&pid) || h.roots.iter().any(|r| tree(*r).contains(&pid)) {
                return None;
            }
            h.roots.push(pid);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let gain = Arc::new(Mutex::new(1.0f32));
        let (s, g) = (stop.clone(), gain.clone());
        let hush = thread::spawn(move || {
            com();
            while !s.load(Ordering::Relaxed) {
                if let Ok(Some(level)) = with_hush(|h| sweep(h, pid)) {
                    *g.lock().unwrap() = level / QUIET;
                }
                for _ in 0..4 {
                    if !s.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(40));
                    }
                }
            }
            with_hush(|h| {
                h.roots.retain(|r| *r != pid);
                let _ = sweep(h, pid);
            });
        });
        let s = stop.clone();
        let ears = thread::spawn(move || {
            com();
            let mut buf: Vec<u8> = Vec::with_capacity(BYTES * 4);
            let mut n = 0u32;
            let r = capture(pid, &s, |x| {
                let k = restore(x, *gain.lock().unwrap());
                for v in x {
                    let v = (v * k).clamp(-1.0, 1.0);
                    buf.extend(((v * 32767.0) as i16).to_le_bytes());
                }
                while buf.len() >= BYTES {
                    // Tam sessizlik gönderilmez.
                    if buf[..BYTES].iter().any(|b| *b != 0) {
                        send(n, &buf[..BYTES]);
                    }
                    n += 1;
                    buf.drain(..BYTES);
                }
            });
            if let Err(e) = r {
                log(&tf!("programın sesi alınamadı: {}", "could not capture the program's sound: {}", e.message()));
            }
        });
        Some(Source { stop, work: vec![hush, ears] })
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for w in self.work.drain(..) {
            let _ = w.join();
        }
    }
}
/// Gelen parçaları sıraya dizer; eksik parçanın yerine sessizlik koyar.
struct Buffer {
    parts: BTreeMap<u32, Vec<u8>>,
    next: Option<u32>,
    out: Vec<i16>,
    lost: u32,
    played: u32,
}

impl Buffer {
    fn new() -> Buffer {
        Buffer { parts: BTreeMap::new(), next: None, out: vec![], lost: 0, played: 0 }
    }

    fn add(&mut self, n: u32, d: &[u8]) {
        if d.len() == BYTES && self.next.is_none_or(|x| n >= x && n - x < 400) {
            self.parts.entry(n).or_insert_with(|| d.to_vec());
        } else if self.next.is_some_and(|x| n > x) {
            self.restart(); // uzun sessizlikten sonra yeniden başladı
            self.parts.insert(n, d.to_vec());
        }
        // Fazla birikirse gecikme olur; en eskiler atılır.
        while self.parts.len() > MOST {
            self.parts.pop_first();
            self.next = self.parts.keys().next().copied();
        }
    }

    fn restart(&mut self) {
        self.parts.clear();
        self.next = None;
    }

    /// `n` örnek (kanal başına) ister.
    fn take(&mut self, n: usize) -> Vec<i16> {
        while self.out.len() < n * 2 {
            let next = match self.next {
                Some(x) => x,
                None if self.parts.len() >= AHEAD => *self.parts.keys().next().unwrap(),
                None => break,
            };
            if self.parts.is_empty() {
                self.next = None; // kurudu; yeniden biriktir
                break;
            }
            match self.parts.remove(&next) {
                Some(d) => self.out.extend(d.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]))),
                None => {
                    self.lost += 1;
                    self.out.extend([0i16; CHUNK * 2]);
                }
            }
            self.played += 1;
            self.next = Some(next + 1);
        }
        let k = self.out.len().min(n * 2);
        let mut v: Vec<i16> = self.out.drain(..k).collect();
        v.resize(n * 2, 0);
        v
    }
}

/// Öbür PC'den gelen sesi bu PC'nin varsayılan çıkışında çalar.
pub struct Player {
    buf: Arc<Mutex<Buffer>>,
    stop: Arc<AtomicBool>,
}

impl Player {
    pub fn new() -> Player {
        let buf = Arc::new(Mutex::new(Buffer::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (b, s) = (buf.clone(), stop.clone());
        thread::spawn(move || {
            com();
            let mut told = false;
            while !s.load(Ordering::Relaxed) {
                // Çıkış değişirse (kulaklık takılması gibi) yenisiyle sürer.
                if let Err(e) = play(&b, &s) {
                    if !std::mem::replace(&mut told, true) {
                        log(&tf!("ses çalınamadı: {}", "could not play sound: {}", e.message()));
                    }
                    thread::sleep(Duration::from_millis(500));
                }
            }
        });
        Player { buf, stop }
    }

    pub fn add(&self, n: u32, d: &[u8]) {
        self.buf.lock().unwrap().add(n, d);
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let b = self.buf.lock().unwrap();
        if b.played > 0 {
            log(&tf!("ses: {:.1} sn çalındı, {} parçada {} eksik", "sound: played {:.1} s, {} chunks, {} missing", b.played as f32 / 200.0, b.played, b.lost));
        }
        drop(b);
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn play(b: &Mutex<Buffer>, stop: &AtomicBool) -> Result<()> {
    unsafe {
        let all = devices()?;
        let d = all.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let id = |d: &IMMDevice| -> Result<String> {
            let p = d.GetId()?;
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
            Ok(s)
        };
        let mine = id(&d)?;
        let c: IAudioClient = d.Activate(CLSCTX_ALL, None)?;
        let ev = Event::new()?;
        c.Initialize(AUDCLNT_SHAREMODE_SHARED, STREAM, 200_000, 0, &format(false), None)?;
        c.SetEventHandle(ev.0)?;
        let size = c.GetBufferSize()?;
        let r: IAudioRenderClient = c.GetService()?;
        c.Start()?;
        let mut looked = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            ev.wait(100);
            let n = size - c.GetCurrentPadding()?;
            if n > 0 {
                let v = b.lock().unwrap().take(n as usize);
                let p = r.GetBuffer(n)?;
                std::ptr::copy_nonoverlapping(v.as_ptr(), p as *mut i16, v.len());
                r.ReleaseBuffer(n, 0)?;
            }
            if looked.elapsed() > Duration::from_secs(1) {
                looked = Instant::now();
                if id(&all.GetDefaultAudioEndpoint(eRender, eConsole)?)? != mine {
                    return Ok(());
                }
            }
        }
        c.Stop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(v: i16) -> Vec<u8> {
        v.to_le_bytes().repeat(CHUNK * 2)
    }

    #[test]
    fn plays_in_order_and_fills_gaps_with_silence() {
        let mut b = Buffer::new();
        b.add(10, &part(1));
        assert_eq!(b.take(CHUNK)[0], 0, "önce biraz birikmeli");
        for n in [12, 11, 14, 15, 16, 12, 17] {
            b.add(n, &part(n as i16));
        }
        let got: Vec<i16> = (0..8).map(|_| b.take(CHUNK)[5]).collect();
        assert_eq!(got, [1, 11, 12, 0, 14, 15, 16, 17]);
        assert_eq!((b.take(CHUNK)[0], b.lost), (0, 1));
        for n in 9000..9010 {
            b.add(n, &part(7));
        }
        assert_eq!(b.take(CHUNK)[0], 7, "uzun aradan sonra sürer");
    }

    #[test]
    fn never_lags_far_behind() {
        let mut b = Buffer::new();
        (0..200).for_each(|n| b.add(n, &part(n as i16)));
        assert!(b.take(CHUNK)[0] >= 180);
    }

    #[test]
    fn finds_own_process_tree() {
        assert!(tree(std::process::id()).contains(&std::process::id()));
        assert!(!tree(std::process::id()).contains(&4));
    }

    #[test]
    fn a_loud_new_sound_is_never_amplified() {
        assert_eq!(restore(&[1e-6, -5e-7], 1e6), 1e6);
        assert_eq!(restore(&[0.2, 1e-7], 1e6), 1.0);
    }

    /// Çok kısık bir ton çalar.
    fn tone(amp: f32, stop: &AtomicBool) -> Result<()> {
        unsafe {
            let c: IAudioClient = devices()?.GetDefaultAudioEndpoint(eRender, eConsole)?.Activate(CLSCTX_ALL, None)?;
            c.Initialize(AUDCLNT_SHAREMODE_SHARED, STREAM, 500_000, 0, &format(true), None)?;
            let ev = Event::new()?;
            c.SetEventHandle(ev.0)?;
            let r: IAudioRenderClient = c.GetService()?;
            c.Start()?;
            let mut t = 0u32;
            while !stop.load(Ordering::Relaxed) {
                ev.wait(50);
                let n = c.GetBufferSize()? - c.GetCurrentPadding()?;
                let p = r.GetBuffer(n)? as *mut f32;
                for i in 0..n as usize {
                    let v = (t as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * amp;
                    (*p.add(i * 2), *p.add(i * 2 + 1)) = (v, v);
                    t = (t + 1) % (RATE * 10);
                }
                r.ReleaseBuffer(n, 0)?;
            }
            c.Stop()
        }
    }

    fn set_level(pid: u32, v: f32) -> Result<()> {
        for s in sessions()?.iter().filter(|s| s.0 == pid) {
            unsafe { s.2.SetMasterVolume(v, NOBODY)? };
        }
        Ok(())
    }

    /// Aşağıdaki testin ayrı süreçte çalıştırdığı ses kaynağı.
    #[test]
    #[ignore]
    fn tone_child() {
        if std::env::var("YANYANA_TON").is_err() {
            return;
        }
        com();
        let stop = AtomicBool::new(false);
        thread::scope(|x| {
            x.spawn(|| {
                com();
                tone(0.01, &stop).unwrap()
            });
            thread::sleep(Duration::from_secs(5));
            stop.store(true, Ordering::Relaxed);
        });
    }

    /// Başka bir programın çok kısık tonuyla: kaynak kısıkken de ses aynı düzeyde
    /// yakalanıyor mu, sonra geri açılıyor mu?
    #[test]
    #[ignore]
    fn captures_while_hushed() {
        com();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "audio::tests::tone_child"])
            .env("YANYANA_TON", "1")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let vol = || sessions().unwrap().into_iter().find(|s| s.0 == pid).map(|s| unsafe { s.2.GetMasterVolume().unwrap() });
        thread::sleep(Duration::from_millis(900));
        set_level(pid, 0.8).unwrap();
        thread::sleep(Duration::from_millis(100));
        let got = Arc::new(Mutex::new(vec![]));
        let g = got.clone();
        let src = Source::new(pid, move |_, d| {
            let e = d.chunks_exact(2).map(|b| (i16::from_le_bytes([b[0], b[1]]) as f64 / 32767.0).powi(2)).sum::<f64>();
            g.lock().unwrap().push((e / (CHUNK * 2) as f64).sqrt());
        })
        .unwrap();
        assert!(Source::new(pid, |_, _| {}).is_none(), "aynı program iki kez yakalanmamalı");
        thread::sleep(Duration::from_millis(1500));
        let hushed = vol().unwrap();
        drop(src);
        let after = vol();
        set_level(pid, 1.0).unwrap();
        let _ = child.kill();
        let _ = child.wait();
        let v = got.lock().unwrap();
        assert!(v.len() > 200, "yalnızca {} paket", v.len());
        let (l, top) = (v[v.len() / 2], v.iter().copied().fold(0.0, f64::max));
        println!("{} paket, düzey {l:.6} (en çok {top:.6}), kaynakta {hushed}, sonra {after:?}", v.len());
        assert_eq!(after, Some(0.8));
        assert!(hushed < 0.0002);
        assert!((l - 0.00707 * 0.8).abs() < 0.0012 && top < 0.02, "düzey korunmadı");
        assert!(!note().exists());
    }
}