//! Dosya listeleme ve kopyalama. Fareyi bekletmemek için kendi bağlantısını kullanır.
//!
//! Kurallar: yalnızca izinli klasörler (`roots`) ve o an sürüklenen dosyalar okunabilir,
//! hiçbir şey silinmez, izin verilmedikçe var olan dosyanın üzerine yazılmaz.

use crate::lang::t;
use crate::net::{send_loop, MsgReader};
use snow::StatelessTransportState;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, Write};
use std::net::{Shutdown, TcpStream};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{FileExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};
use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING};

pub type Res<T> = Result<T, String>;

const PING: u8 = 0;
const ROOTS: u8 = 1;
const LIST: u8 = 2;
const TREE: u8 = 3;
const READ: u8 = 4;
const EXISTS: u8 = 5;
const FETCH: u8 = 6;
/// Dosyalar kopyalandı (Ctrl+C); öbür PC'nin panosuna konur.
const CLIP: u8 = 7;
const OK: u8 = 100;
const ERR: u8 = 101;

/// Bir okuma isteğinin boyu.
const CHUNK: u32 = 64_000;
const MAX_ITEMS: usize = 20_000;
/// Yoldaki istek sayısı. Az tutulur ki dosya kopyalanırken fare paketleri kuyrukta beklemesin.
const WINDOW: usize = 12;
const WINDOW_ACTIVE: usize = 4;
const CALL_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub dir: bool,
    pub size: u64,
}

/// Kopyalanacak tek dosya veya klasör. `rel`: hedef klasöre göre yolu.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub src: String,
    pub rel: String,
    pub dir: bool,
    pub size: u64,
    pub modified: u64,
}

#[derive(Default)]
struct Out(Vec<u8>);

impl Out {
    fn n(&mut self, v: u64) -> &mut Self {
        self.0.extend(v.to_le_bytes());
        self
    }
    fn s(&mut self, v: &str) -> &mut Self {
        self.n(v.len() as u64);
        self.0.extend(v.as_bytes());
        self
    }
    fn item(&mut self, i: &Item) {
        self.s(&i.src).s(&i.rel).n(i.dir as u64).n(i.size).n(i.modified);
    }
}

struct In<'a>(&'a [u8]);

impl In<'_> {
    fn n(&mut self) -> Res<u64> {
        if self.0.len() < 8 {
            return Err(t("bozuk veri", "corrupt data").into());
        }
        let (a, b) = self.0.split_at(8);
        self.0 = b;
        Ok(u64::from_le_bytes(a.try_into().unwrap()))
    }
    fn s(&mut self) -> Res<String> {
        let n = self.n()? as usize;
        if n > self.0.len() {
            return Err(t("bozuk veri", "corrupt data").into());
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        String::from_utf8(a.to_vec()).map_err(|_| t("bozuk veri", "corrupt data").into())
    }
    fn list<T>(&mut self, mut f: impl FnMut(&mut Self) -> Res<T>) -> Res<Vec<T>> {
        let n = self.n()? as usize;
        if n > 200_000 {
            return Err(t("bozuk veri", "corrupt data").into());
        }
        (0..n).map(|_| f(self)).collect()
    }
    fn item(&mut self) -> Res<Item> {
        Ok(Item { src: self.s()?, rel: self.s()?, dir: self.n()? != 0, size: self.n()?, modified: self.n()? })
    }
}

fn text(e: io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => t("dosya veya klasör bulunamadı", "file or folder not found").into(),
        io::ErrorKind::PermissionDenied => t("erişim izni yok", "access denied").into(),
        io::ErrorKind::StorageFull => t("diskte yer kalmadı", "the disk is full").into(),
        _ => e.to_string(),
    }
}

/// Ekranda göstermek ve göndermek için `\\?\` öneki olmadan.
fn plain(p: &Path) -> Option<String> {
    let s = p.to_str()?;
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return Some(format!(r"\\{rest}"));
    }
    Some(s.strip_prefix(r"\\?\").unwrap_or(s).to_string())
}

/// Verilen dosya ve klasörleri, içindekilerle birlikte listeler. Bağlantı klasörleri izlenmez.
pub fn tree(paths: &[PathBuf]) -> Res<Vec<Item>> {
    let mut out = Vec::new();
    let mut todo: VecDeque<(PathBuf, String)> = VecDeque::new();
    for p in paths {
        let name = p.file_name().and_then(|n| n.to_str()).ok_or(t("bu öğe kopyalanamaz", "this item cannot be copied"))?;
        todo.push_back((p.clone(), name.to_string()));
    }
    while let Some((p, rel)) = todo.pop_front() {
        let m = fs::symlink_metadata(&p).map_err(text)?;
        if m.file_type().is_symlink() {
            continue;
        }
        if out.len() >= MAX_ITEMS {
            return Err(tf!("çok fazla dosya var (en çok {MAX_ITEMS})", "too many files (at most {MAX_ITEMS})"));
        }
        let modified = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
        let src = plain(&p).ok_or(t("desteklenmeyen dosya adı", "unsupported file name"))?;
        let size = if m.is_dir() { 0 } else { m.len() };
        out.push(Item { src, rel: rel.clone(), dir: m.is_dir(), size, modified });
        if m.is_dir() {
            for e in fs::read_dir(&p).map_err(text)?.flatten() {
                if let Some(n) = e.file_name().to_str() {
                    todo.push_back((e.path(), format!("{rel}\\{n}")));
                }
            }
        }
    }
    Ok(out)
}

/// Karşıdan gelen göreli yol hedef klasörün dışına çıkamaz.
fn safe_join(dest: &Path, rel: &str) -> Res<PathBuf> {
    let r = Path::new(rel);
    let ok = !rel.is_empty()
        && !rel.contains(':')
        && r.components().all(|c| matches!(c, Component::Normal(_)));
    ok.then(|| dest.join(r)).ok_or_else(|| t("geçersiz dosya adı", "invalid file name").into())
}

/// `overwrite` değilse var olan dosyaya dokunmaz ve `false` döner.
fn move_into_place(from: &Path, to: &Path, overwrite: bool) -> Res<bool> {
    let w = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
    let flags = if overwrite { MOVEFILE_REPLACE_EXISTING } else { 0 };
    if unsafe { MoveFileExW(w(from).as_ptr(), w(to).as_ptr(), flags) } != 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    if !overwrite && to.exists() {
        return Ok(false);
    }
    Err(text(e))
}

type Reply = Sender<Res<Vec<u8>>>;

/// Açık bir dosya bağlantısı.
pub struct Rpc {
    out: SyncSender<Vec<u8>>,
    pending: Mutex<HashMap<u32, Reply>>,
    next: AtomicU32,
    alive: AtomicBool,
    hub: Arc<Hub>,
}

impl Rpc {
    fn start(&self, kind: u8, body: &[u8]) -> Res<Receiver<Res<Vec<u8>>>> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = channel();
        self.pending.lock().unwrap().insert(id, tx);
        let mut m = Vec::with_capacity(5 + body.len());
        m.push(kind);
        m.extend(id.to_le_bytes());
        m.extend(body);
        // Kapanma `alive`ı önce, `pending`i sonra temizler; burada da eklemeden sonra bakılır.
        if !self.alive.load(Ordering::SeqCst) || self.out.send(m).is_err() {
            return Err(t("bağlantı yok", "not connected").into());
        }
        Ok(rx)
    }

    fn call(&self, kind: u8, body: &[u8]) -> Res<Vec<u8>> {
        match self.start(kind, body)?.recv_timeout(CALL_TIMEOUT) {
            Ok(r) => r,
            Err(RecvTimeoutError::Timeout) => Err(t("öbür PC cevap vermedi", "the other PC did not answer").into()),
            Err(RecvTimeoutError::Disconnected) => Err(t("bağlantı koptu", "connection lost").into()),
        }
    }

    pub fn roots(&self) -> Res<Vec<Entry>> {
        let b = self.call(ROOTS, &[])?;
        In(&b).list(|i| Ok(Entry { name: i.s()?, path: i.s()?, dir: true, size: 0 }))
    }

    pub fn list(&self, path: &str) -> Res<Vec<Entry>> {
        let mut o = Out::default();
        o.s(path);
        let b = self.call(LIST, &o.0)?;
        In(&b).list(|i| Ok(Entry { name: i.s()?, path: i.s()?, dir: i.n()? != 0, size: i.n()? }))
    }

    pub fn tree(&self, paths: &[String]) -> Res<Vec<Item>> {
        let mut o = Out::default();
        o.n(paths.len() as u64);
        paths.iter().for_each(|p| {
            o.s(p);
        });
        let b = self.call(TREE, &o.0)?;
        In(&b).list(|i| i.item())
    }

    /// Hedefte zaten var olan dosyalar.
    fn exists(&self, dest: &str, items: &[Item]) -> Res<Vec<String>> {
        let files: Vec<_> = items.iter().filter(|i| !i.dir).collect();
        let mut o = Out::default();
        o.s(dest).n(files.len() as u64);
        files.iter().for_each(|i| {
            o.s(&i.rel);
        });
        let b = self.call(EXISTS, &o.0)?;
        In(&b).list(|i| i.s())
    }

    fn close(&self) {
        self.alive.store(false, Ordering::SeqCst);
        self.pending.lock().unwrap().clear();
    }
}

/// Karşıdaki dosyayı sırayla okur; birkaç parçayı önceden ister.
pub struct RemoteFile {
    rpc: Arc<Rpc>,
    path: String,
    pub size: u64,
    /// Sıradaki istenecek yer.
    ask: u64,
    pub pos: u64,
    waiting: VecDeque<(u32, Receiver<Res<Vec<u8>>>)>,
    buf: Vec<u8>,
    buf_at: usize,
}

impl RemoteFile {
    pub fn new(rpc: Arc<Rpc>, path: String, size: u64) -> Self {
        RemoteFile { rpc, path, size, ask: 0, pos: 0, waiting: VecDeque::new(), buf: vec![], buf_at: 0 }
    }

    pub fn seek(&mut self, pos: u64) {
        if pos != self.pos {
            self.waiting.clear();
            self.buf.clear();
            self.buf_at = 0;
            (self.pos, self.ask) = (pos, pos);
        }
    }

    /// Dosya sonunda 0 döner.
    pub fn read(&mut self, out: &mut [u8]) -> Res<usize> {
        if self.buf_at == self.buf.len() {
            let window = if self.rpc.hub.busy_mouse.load(Ordering::Relaxed) { WINDOW_ACTIVE } else { WINDOW };
            while self.waiting.len() < window && self.ask < self.size {
                let len = (self.size - self.ask).min(CHUNK as u64) as u32;
                let mut o = Out::default();
                o.s(&self.path).n(self.ask).n(len as u64);
                self.waiting.push_back((len, self.rpc.start(READ, &o.0)?));
                self.ask += len as u64;
            }
            let Some((len, rx)) = self.waiting.pop_front() else { return Ok(0) };
            self.buf = match rx.recv_timeout(CALL_TIMEOUT) {
                Ok(r) => r?,
                Err(_) => return Err(t("bağlantı koptu", "connection lost").into()),
            };
            self.buf_at = 0;
            if self.buf.len() != len as usize {
                return Err(t("dosya kopyalanırken değişti", "the file changed while copying").into());
            }
        }
        let n = out.len().min(self.buf.len() - self.buf_at);
        out[..n].copy_from_slice(&self.buf[self.buf_at..self.buf_at + n]);
        self.buf_at += n;
        self.pos += n as u64;
        Ok(n)
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Copied {
    pub files: u64,
    pub skipped: u64,
}

/// Karşıdaki dosyaları `dest` içine kopyalar. Yarım kalan dosya geride bırakılmaz.
fn fetch(
    rpc: &Arc<Rpc>,
    dest: &Path,
    items: &[Item],
    overwrite: bool,
    mut step: impl FnMut(u64) -> bool,
) -> Res<Copied> {
    let mut done = Copied::default();
    let mut buf = vec![0u8; CHUNK as usize];
    for i in items {
        let to = safe_join(dest, &i.rel)?;
        if i.dir {
            fs::create_dir_all(&to).map_err(text)?;
            continue;
        }
        if to.is_dir() || (!overwrite && to.exists()) {
            done.skipped += 1;
            step(i.size);
            continue;
        }
        let parent = to.parent().ok_or(t("geçersiz hedef", "invalid destination"))?;
        fs::create_dir_all(parent).map_err(text)?;
        let name = to.file_name().unwrap().to_string_lossy();
        let (part, mut f) = (0..100)
            .find_map(|n| {
                let p = parent.join(format!("{name}.{n}.yanyana-yarim"));
                File::options().write(true).create_new(true).open(&p).ok().map(|f| (p, f))
            })
            .ok_or(t("hedef klasöre yazılamıyor", "cannot write to the destination folder"))?;
        let r = (|| {
            let mut src = RemoteFile::new(rpc.clone(), i.src.clone(), i.size);
            loop {
                let n = src.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                f.write_all(&buf[..n]).map_err(text)?;
                if !step(n as u64) {
                    return Err(t("iptal edildi", "cancelled").to_string());
                }
            }
            if i.modified != 0 {
                let _ = f.set_modified(UNIX_EPOCH + Duration::from_secs(i.modified));
            }
            drop(f);
            move_into_place(&part, &to, overwrite)
        })();
        match r {
            Ok(true) => done.files += 1,
            Ok(false) => {
                let _ = fs::remove_file(&part);
                done.skipped += 1;
            }
            Err(e) => {
                let _ = fs::remove_file(&part); // yalnızca kendi yarım dosyamız
                return Err(format!("{}: {e}", i.rel));
            }
        }
    }
    Ok(done)
}

pub enum Answer {
    Overwrite,
    Skip,
    Cancel,
}

type OnClip = Box<dyn Fn(Vec<String>) + Send + Sync>;

/// Dosya işlerinin merkezi. Bağlantı kopup gelse de aynı kalır.
pub struct Hub {
    roots: Vec<(String, PathBuf)>,
    current: Mutex<Option<Arc<Rpc>>>,
    /// Sürüklenip bırakılan, bu yüzden karşının okuyabileceği dosyalar.
    offered: Mutex<HashSet<String>>,
    /// Son kopyalananlar; öbür PC yalnızca bunları okuyabilir. Yapıştırma sürerken yeni bir
    /// şey kopyalanırsa yarım kalmasın diye birkaçı tutulur.
    clipped: Mutex<VecDeque<Vec<PathBuf>>>,
    on_clip: Mutex<Option<OnClip>>,
    served: AtomicU64,
    open: Mutex<HashMap<String, (Arc<File>, Instant)>>,
    pub cancel: AtomicBool,
    /// Fare öbür ekrandayken aktarım biraz yavaşlar.
    busy_mouse: Arc<AtomicBool>,
    on_link: Box<dyn Fn(bool) + Send + Sync>,
}

impl Hub {
    pub fn new(
        roots: Vec<(String, PathBuf)>,
        busy_mouse: Arc<AtomicBool>,
        on_link: Box<dyn Fn(bool) + Send + Sync>,
    ) -> Arc<Hub> {
        let roots = roots.into_iter().filter_map(|(n, p)| Some((n, fs::canonicalize(p).ok()?))).collect();
        Arc::new(Hub {
            roots,
            current: Default::default(),
            offered: Default::default(),
            clipped: Default::default(),
            on_clip: Default::default(),
            served: Default::default(),
            open: Default::default(),
            cancel: Default::default(),
            busy_mouse,
            on_link,
        })
    }

    pub fn rpc(&self) -> Res<Arc<Rpc>> {
        self.current.lock().unwrap().clone().ok_or_else(|| t("öbür PC bağlı değil", "the other PC is not connected").into())
    }

    fn allowed(&self, p: &str) -> Res<PathBuf> {
        let c = fs::canonicalize(p).map_err(text)?;
        if self.roots.iter().any(|(_, r)| c.starts_with(r)) {
            Ok(c)
        } else {
            Err(t("bu klasöre izin yok", "this folder is not shared").into())
        }
    }

    /// İzinli klasörlerin yanında, kullanıcının kopyaladığı dosyalar da okunabilir (yazılamaz).
    fn readable(&self, p: &str) -> Res<PathBuf> {
        self.allowed(p).or_else(|e| {
            let c = fs::canonicalize(p).map_err(text)?;
            let ok = self.clipped.lock().unwrap().iter().flatten().any(|r| c.starts_with(r));
            ok.then_some(c).ok_or(e)
        })
    }

    /// Öbür PC'de dosya kopyalanınca yolları buraya gelir.
    pub fn set_clip(&self, f: OnClip) {
        *self.on_clip.lock().unwrap() = Some(f);
    }

    /// Bu PC'de kopyalanan dosyaları öbür PC'nin panosuna koyar; içerik ancak yapıştırılınca gider.
    pub fn share_clip(&self, paths: &[PathBuf]) -> Res<()> {
        let real = paths.iter().map(fs::canonicalize).collect::<io::Result<Vec<_>>>().map_err(text)?;
        let mut o = Out::default();
        o.n(real.len() as u64);
        for p in &real {
            o.s(&plain(p).ok_or(t("desteklenmeyen dosya adı", "unsupported file name"))?);
        }
        let mut c = self.clipped.lock().unwrap();
        c.push_back(real);
        if c.len() > 4 {
            c.pop_front();
        }
        drop(c);
        self.rpc()?.call(CLIP, &o.0).map(drop)
    }

    fn open(&self, path: &str) -> Res<Arc<File>> {
        let mut o = self.open.lock().unwrap();
        o.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(5));
        if let Some((f, t)) = o.get_mut(path) {
            *t = Instant::now();
            return Ok(f.clone());
        }
        let real = if self.offered.lock().unwrap().contains(path) { PathBuf::from(path) } else { self.readable(path)? };
        let f = Arc::new(File::open(real).map_err(text)?);
        o.insert(path.to_string(), (f.clone(), Instant::now()));
        Ok(f)
    }

    fn serve(self: &Arc<Self>, rpc: &Arc<Rpc>, kind: u8, body: &[u8]) -> Res<Vec<u8>> {
        let mut i = In(body);
        let mut o = Out::default();
        match kind {
            ROOTS => {
                o.n(self.roots.len() as u64);
                for (n, p) in &self.roots {
                    o.s(n).s(&plain(p).unwrap_or_default());
                }
            }
            LIST => {
                let dir = self.allowed(&i.s()?)?;
                let mut v = Vec::new();
                for e in fs::read_dir(dir).map_err(text)?.flatten() {
                    let (Ok(m), Some(name), Some(path)) =
                        (e.metadata(), e.file_name().to_str().map(String::from), plain(&e.path()))
                    else {
                        continue;
                    };
                    // Gizli ve sistem dosyaları gösterilmez.
                    if m.file_attributes() & 0x6 != 0 || m.file_type().is_symlink() {
                        continue;
                    }
                    v.push(Entry { name, path, dir: m.is_dir(), size: if m.is_dir() { 0 } else { m.len() } });
                }
                v.sort_by_cached_key(|e| (!e.dir, e.name.to_lowercase()));
                o.n(v.len() as u64);
                for e in v {
                    o.s(&e.name).s(&e.path).n(e.dir as u64).n(e.size);
                }
            }
            TREE => {
                let paths = i.list(|i| i.s())?;
                let paths = paths.iter().map(|p| self.readable(p)).collect::<Res<Vec<_>>>()?;
                let v = tree(&paths)?;
                o.n(v.len() as u64);
                v.iter().for_each(|x| o.item(x));
            }
            CLIP => {
                let v = i.list(|i| i.s())?;
                if let Some(f) = &*self.on_clip.lock().unwrap() {
                    f(v);
                }
            }
            READ => {
                let (path, at, len) = (i.s()?, i.n()?, i.n()?);
                let f = self.open(&path)?;
                let mut b = vec![0u8; len.min(CHUNK as u64) as usize];
                let mut n = 0;
                while n < b.len() {
                    match f.seek_read(&mut b[n..], at + n as u64).map_err(text)? {
                        0 => break,
                        k => n += k,
                    }
                }
                b.truncate(n);
                self.served.fetch_add(n as u64, Ordering::Relaxed);
                return Ok(b);
            }
            EXISTS => {
                let dest = self.allowed(&i.s()?)?;
                let names = i.list(|i| i.s())?;
                let v: Vec<_> = names.iter().filter(|n| safe_join(&dest, n).is_ok_and(|p| p.exists())).collect();
                o.n(v.len() as u64);
                v.iter().for_each(|n| {
                    o.s(n);
                });
            }
            FETCH => {
                let (dest, over) = (self.allowed(&i.s()?)?, i.n()? != 0);
                let items = i.list(|i| i.item())?;
                let c = fetch(rpc, &dest, &items, over, |_| true)?;
                o.n(c.files).n(c.skipped);
            }
            _ => return Err(t("bilinmeyen istek", "unknown request").into()),
        }
        Ok(o.0)
    }

    /// Bu PC'deki dosyaları öbür PC'deki `dest` klasörüne kopyalar.
    pub fn upload(
        &self,
        paths: &[PathBuf],
        dest: &str,
        ask: impl FnOnce(&[String]) -> Answer,
        progress: impl Fn(u64, u64),
    ) -> Res<Copied> {
        let rpc = self.rpc()?;
        let items = tree(paths)?;
        let Some(over) = decide(rpc.exists(dest, &items)?, ask) else { return Err(t("iptal edildi", "cancelled").into()) };
        let total = items.iter().map(|i| i.size).sum();
        self.cancel.store(false, Ordering::SeqCst);
        self.served.store(0, Ordering::SeqCst);
        *self.offered.lock().unwrap() = items.iter().filter(|i| !i.dir).map(|i| i.src.clone()).collect();
        let r = (|| {
            let mut o = Out::default();
            o.s(dest).n(over as u64).n(items.len() as u64);
            items.iter().for_each(|i| o.item(i));
            let rx = rpc.start(FETCH, &o.0)?;
            loop {
                match rx.recv_timeout(Duration::from_millis(150)) {
                    Ok(r) => {
                        let b = r?;
                        let mut i = In(&b);
                        return Ok(Copied { files: i.n()?, skipped: i.n()? });
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        progress(self.served.load(Ordering::Relaxed).min(total), total);
                        if self.cancel.load(Ordering::SeqCst) {
                            // Karşı taraf artık okuyamaz, kopyalama orada durur.
                            self.offered.lock().unwrap().clear();
                            self.open.lock().unwrap().clear();
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => return Err(t("bağlantı koptu", "connection lost").into()),
                }
            }
        })();
        self.offered.lock().unwrap().clear();
        self.open.lock().unwrap().clear();
        if r.is_err() && self.cancel.load(Ordering::SeqCst) {
            return Err(t("iptal edildi", "cancelled").into());
        }
        r
    }

    /// Öbür PC'deki dosyaları bu PC'deki `dest` klasörüne kopyalar.
    pub fn download(
        &self,
        paths: &[String],
        dest: &Path,
        ask: impl FnOnce(&[String]) -> Answer,
        progress: impl Fn(u64, u64),
    ) -> Res<Copied> {
        let rpc = self.rpc()?;
        let items = rpc.tree(paths)?;
        let have = items
            .iter()
            .filter(|i| !i.dir && safe_join(dest, &i.rel).is_ok_and(|p| p.exists()))
            .map(|i| i.rel.clone())
            .collect();
        let Some(over) = decide(have, ask) else { return Err(t("iptal edildi", "cancelled").into()) };
        let total = items.iter().map(|i| i.size).sum();
        self.cancel.store(false, Ordering::SeqCst);
        let (mut done, mut shown) = (0, Instant::now());
        fetch(&rpc, dest, &items, over, |n| {
            done += n;
            if shown.elapsed() > Duration::from_millis(150) {
                progress(done, total);
                shown = Instant::now();
            }
            !self.cancel.load(Ordering::SeqCst)
        })
    }

    /// Bağlantı bitene kadar bekler.
    pub fn run(self: &Arc<Self>, s: TcpStream, t: StatelessTransportState) -> io::Result<()> {
        let t = Arc::new(t);
        let (out, rx) = sync_channel::<Vec<u8>>(64);
        let rpc = Arc::new(Rpc {
            out: out.clone(),
            pending: Default::default(),
            next: AtomicU32::new(1),
            alive: AtomicBool::new(true),
            hub: self.clone(),
        });
        let (ws, wt) = (s.try_clone()?, t.clone());
        thread::spawn(move || {
            let _ = send_loop(ws, wt, rx);
        });

        // İşçiler: okuma istekleri sıraya girer, uzun işler kendi iş parçacığında çalışır.
        let (jobs, queue) = channel::<(u8, u32, Vec<u8>)>();
        let queue = Arc::new(Mutex::new(queue));
        let run = |me: &Arc<Self>, rpc: &Arc<Rpc>, (kind, id, body): (u8, u32, Vec<u8>)| {
            let (tag, body) = match me.serve(rpc, kind, &body) {
                Ok(b) => (OK, b),
                Err(e) => (ERR, e.into_bytes()),
            };
            let mut m = Vec::with_capacity(5 + body.len());
            m.push(tag);
            m.extend(id.to_le_bytes());
            m.extend(body);
            let _ = rpc.out.send(m);
        };
        for _ in 0..3 {
            let (me, rpc, queue) = (self.clone(), rpc.clone(), queue.clone());
            thread::spawn(move || loop {
                let j = queue.lock().unwrap().recv();
                match j {
                    Ok(j) => run(&me, &rpc, j),
                    Err(_) => break,
                }
            });
        }

        let mut shown = false;
        let r = (|| {
            let mut reader = MsgReader::new(s.try_clone()?, t);
            loop {
                let m = reader.next()?;
                if !shown {
                    shown = true;
                    *self.current.lock().unwrap() = Some(rpc.clone());
                    (self.on_link)(true);
                }
                if m[0] == PING {
                    continue;
                }
                if m.len() < 5 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "bozuk mesaj"));
                }
                let id = u32::from_le_bytes(m[1..5].try_into().unwrap());
                let body = m[5..].to_vec();
                match m[0] {
                    OK | ERR => {
                        if let Some(tx) = rpc.pending.lock().unwrap().remove(&id) {
                            let r = if m[0] == OK { Ok(body) } else { Err(String::from_utf8_lossy(&body).into()) };
                            let _ = tx.send(r);
                        }
                    }
                    READ => {
                        let _ = jobs.send((READ, id, body));
                    }
                    kind => {
                        let (me, rpc) = (self.clone(), rpc.clone());
                        thread::spawn(move || run(&me, &rpc, (kind, id, body)));
                    }
                }
            }
        })();
        rpc.close();
        let _ = s.shutdown(Shutdown::Both);
        let mut cur = self.current.lock().unwrap();
        if cur.as_ref().is_some_and(|c| Arc::ptr_eq(c, &rpc)) {
            *cur = None;
            drop(cur);
            (self.on_link)(false);
        }
        r
    }
}

fn decide(have: Vec<String>, ask: impl FnOnce(&[String]) -> Answer) -> Option<bool> {
    if have.is_empty() {
        return Some(false);
    }
    match ask(&have) {
        Answer::Overwrite => Some(true),
        Answer::Skip => Some(false),
        Answer::Cancel => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::Net;
    use std::net::TcpListener;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(n: &str) -> Tmp {
            let p = std::env::temp_dir().join(format!("yanyana-test-{}-{n}", std::process::id()));
            fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// a: dosyaları gösteren taraf, b: panelin olduğu taraf.
    fn pair(a: &Path, b: &Path) -> (Arc<Hub>, Arc<Hub>) {
        let hub = |p: &Path| Hub::new(vec![("Kök".into(), p.into())], Default::default(), Box::new(|_| {}));
        let (ha, hb) = (hub(a), hub(b));
        let net = |h: &Arc<Hub>| {
            let n = Net::new([9; 32], Arc::new(|_| {}), Arc::new(|_| {}));
            let h = h.clone();
            n.set_files(Arc::new(move |s, t| h.run(s, t)));
            n
        };
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        net(&ha).run_server(l, |_| {});
        net(&hb).run_client(addr, |_| {});
        for _ in 0..200 {
            if ha.rpc().is_ok() && hb.rpc().is_ok() {
                return (ha, hb);
            }
            thread::sleep(Duration::from_millis(25));
        }
        panic!("bağlanmadı");
    }

    fn noise(n: usize) -> Vec<u8> {
        (0..n as u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect()
    }
    fn no_ask(_: &[String]) -> Answer {
        panic!("sormamalıydı")
    }

    #[test]
    fn lists_and_copies_both_ways() {
        let (a, b) = (Tmp::new("a1"), Tmp::new("b1"));
        let data = noise(5_000_003);
        fs::create_dir_all(a.0.join("klasör/iç")).unwrap();
        fs::write(a.0.join("klasör/iç/büyük.bin"), &data).unwrap();
        fs::write(a.0.join("klasör/boş.txt"), b"").unwrap();
        fs::write(a.0.join("ğüş.txt"), "selam").unwrap();
        let (_ha, hb) = pair(&a.0, &b.0);

        let root = hb.rpc().unwrap().roots().unwrap().remove(0);
        let l = hb.rpc().unwrap().list(&root.path).unwrap();
        assert_eq!(l.iter().map(|e| (&*e.name, e.dir)).collect::<Vec<_>>(), [("klasör", true), ("ğüş.txt", false)]);

        let got = hb.download(&[l[0].path.clone()], &b.0, no_ask, |_, _| {}).unwrap();
        assert_eq!(got, Copied { files: 2, skipped: 0 });
        assert_eq!(fs::read(b.0.join("klasör/iç/büyük.bin")).unwrap(), data);
        assert_eq!(fs::read(b.0.join("klasör/boş.txt")).unwrap(), b"");

        // Windows Gezgini'nin göreceği hali.
        let mut seen = crate::drag::tests::read_like_explorer(hb.clone(), vec![l[0].path.clone()]);
        seen.sort();
        assert_eq!(seen.len(), 4);
        assert_eq!(seen[3], ("klasör\\iç\\büyük.bin".to_string(), data.clone()));

        // İzinli klasörün dışındaki dosya da sürüklenince gider.
        let out = Tmp::new("disari1");
        fs::write(out.0.join("yeni.bin"), &data).unwrap();
        hb.upload(&[out.0.join("yeni.bin")], &l[0].path, no_ask, |_, _| {}).unwrap();
        assert_eq!(fs::read(a.0.join("klasör/yeni.bin")).unwrap(), data);
    }

    #[test]
    fn never_overwrites_without_permission() {
        let (a, b) = (Tmp::new("a2"), Tmp::new("b2"));
        fs::write(a.0.join("x.txt"), "uzak").unwrap();
        fs::write(b.0.join("x.txt"), "yerel").unwrap();
        let (_ha, hb) = pair(&a.0, &b.0);
        let root = hb.rpc().unwrap().roots().unwrap().remove(0).path;
        let src = [format!("{root}\\x.txt")];
        let local = || fs::read_to_string(b.0.join("x.txt")).unwrap();

        assert!(hb.download(&src, &b.0, |_| Answer::Cancel, |_, _| {}).is_err());
        let r = hb.download(&src, &b.0, |v| { assert_eq!(v, ["x.txt"]); Answer::Skip }, |_, _| {});
        assert_eq!(r.unwrap(), Copied { files: 0, skipped: 1 });
        assert_eq!(local(), "yerel");

        hb.upload(&[b.0.join("x.txt")], &root, |_| Answer::Skip, |_, _| {}).unwrap();
        assert_eq!(fs::read_to_string(a.0.join("x.txt")).unwrap(), "uzak");

        hb.download(&src, &b.0, |_| Answer::Overwrite, |_, _| {}).unwrap();
        assert_eq!(local(), "uzak");
        assert_eq!(fs::read_dir(&b.0).unwrap().count(), 1, "yarım dosya kalmamalı");
    }

    #[test]
    fn stays_inside_allowed_folders() {
        let (a, b, secret) = (Tmp::new("a3"), Tmp::new("b3"), Tmp::new("gizli3"));
        fs::write(secret.0.join("s.txt"), "gizli").unwrap();
        let (_ha, hb) = pair(&a.0, &b.0);
        let rpc = hb.rpc().unwrap();
        let root = rpc.roots().unwrap().remove(0).path;
        let s = secret.0.to_str().unwrap().to_string();
        assert!(rpc.list(&s).is_err());
        assert!(rpc.list(&format!("{root}\\..")).is_err());
        assert!(rpc.tree(&[format!("{s}\\s.txt")]).is_err());
        assert!(RemoteFile::new(rpc.clone(), format!("{s}\\s.txt"), 5).read(&mut [0; 5]).is_err());
        assert!(hb.upload(&[secret.0.join("s.txt")], &s, no_ask, |_, _| {}).is_err());
        for bad in ["..\\x", "C:\\x", "a\\..\\..\\x", "\\x", "x:akış", ""] {
            assert!(safe_join(&a.0, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn copied_files_can_be_pasted_on_the_other_pc() {
        let (a, b, out) = (Tmp::new("a5"), Tmp::new("b5"), Tmp::new("disari5"));
        let data = noise(300_000);
        fs::create_dir(out.0.join("klasör")).unwrap();
        fs::write(out.0.join("klasör/ğ.bin"), &data).unwrap();
        fs::write(out.0.join("tek.txt"), "selam").unwrap();
        fs::write(out.0.join("gizli.txt"), "gizli").unwrap();
        let (ha, hb) = pair(&a.0, &b.0);
        let (tx, rx) = channel();
        let tx = Mutex::new(tx);
        hb.set_clip(Box::new(move |v| tx.lock().unwrap().send(v).unwrap()));
        ha.share_clip(&[out.0.join("klasör"), out.0.join("tek.txt")]).unwrap();
        let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut seen = crate::drag::tests::read_like_explorer(hb.clone(), got.clone());
        seen.sort();
        let want = [("klasör".to_string(), vec![]), ("klasör\\ğ.bin".into(), data), ("tek.txt".into(), b"selam".to_vec())];
        assert!(seen == want);
        // Kopyalanmayan komşu dosya okunamaz, kopyalanan klasöre yazılamaz.
        let rpc = hb.rpc().unwrap();
        assert!(rpc.tree(&[got[1].replace("tek", "gizli")]).is_err());
        assert!(hb.upload(&[out.0.join("tek.txt")], &got[0], no_ask, |_, _| {}).is_err());
    }

    #[test]
    fn cancel_leaves_nothing_behind() {
        let (a, b) = (Tmp::new("a4"), Tmp::new("b4"));
        fs::write(a.0.join("x.bin"), noise(40_000_000)).unwrap();
        let (_ha, hb) = pair(&a.0, &b.0);
        let root = hb.rpc().unwrap().roots().unwrap().remove(0).path;
        let h = hb.clone();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            h.cancel.store(true, Ordering::SeqCst);
        });
        let r = hb.download(&[format!("{root}\\x.bin")], &b.0, no_ask, |_, _| {});
        t.join().unwrap();
        assert!(r.unwrap_err().contains("iptal"));
        assert_eq!(fs::read_dir(&b.0).unwrap().count(), 0);
    }
}
