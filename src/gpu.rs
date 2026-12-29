//! Ekran kartı işleri: pencere yakalama, H.264 sıkıştırma ve açma, renk dönüşümü.

#![allow(non_upper_case_globals)] // Windows sabit adları

use crate::lang::t;
use std::mem::ManuallyDrop;
use std::sync::mpsc::{sync_channel, Receiver};
use std::time::{Duration, Instant};
use windows::core::{Interface, Result, GUID, VARIANT};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Performance::*;
use windows::Win32::System::WinRT::Direct3D11::*;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

/// Yüksek çözünürlüklü saat, 100 ns birimiyle. Yakalanan karelerin zamanıyla aynı saattir.
pub fn clock() -> i64 {
    let (mut c, mut f) = (0i64, 0i64);
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
        let _ = QueryPerformanceFrequency(&mut f);
    }
    (c as i128 * 10_000_000 / f.max(1) as i128) as i64
}

pub fn init_thread() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    }
}

/// Ekran kartı sıkıştırıcısının ilk açılışı saniyeler sürebilir; pencere kaydırılırken
/// beklenmesin diye program açılırken bir kez açılıp kapatılır.
pub fn warm_up() -> std::thread::JoinHandle<()> {
    std::thread::spawn(|| {
        init_thread();
        let _ = Gpu::new().and_then(|g| Encoder::new(&g, (640, 480), 1_000_000).map(drop));
    })
}

fn fail(s: &str) -> windows::core::Error {
    windows::core::Error::new(E_FAIL, s)
}

pub struct Gpu {
    pub dev: ID3D11Device,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    ctx: ID3D11DeviceContext,
    mgr: IMFDXGIDeviceManager,
    pub name: String,
    luid: LUID,
}

impl Gpu {
    /// Ekranı süren kart; pencere görüntüsü zaten onun belleğindedir.
    pub fn new() -> Result<Gpu> {
        unsafe {
            let (mut dev, mut ctx) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )?;
            let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev.unwrap(), ctx.unwrap());
            let _ = dev.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            let d = dev.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()?;
            let end = d.Description.iter().position(|c| *c == 0).unwrap_or(d.Description.len());
            let (mut token, mut mgr) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
            let mgr = mgr.unwrap();
            mgr.ResetDevice(&dev, token)?;
            Ok(Gpu {
                vdev: dev.cast()?,
                vctx: ctx.cast()?,
                ctx,
                mgr,
                name: String::from_utf16_lossy(&d.Description[..end]),
                luid: d.AdapterLuid,
                dev,
            })
        }
    }

    pub fn texture(&self, w: u32, h: u32, format: DXGI_FORMAT, bind: D3D11_BIND_FLAG) -> Result<ID3D11Texture2D> {
        let d = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind.0 as u32,
            ..Default::default()
        };
        let mut t = None;
        unsafe { self.dev.CreateTexture2D(&d, None, Some(&mut t))? };
        Ok(t.unwrap())
    }
}

/// Renk biçimi ve boyut dönüşümünü ekran kartında yapar.
pub struct Convert {
    en: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
}

const RGB: D3D11_VIDEO_PROCESSOR_COLOR_SPACE = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
/// BT.709, 16-235.
const YUV: D3D11_VIDEO_PROCESSOR_COLOR_SPACE = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0x14 };

impl Convert {
    pub fn new(g: &Gpu, from: (u32, u32), to: (u32, u32), to_yuv: bool) -> Result<Convert> {
        let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
        let d = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: from.0,
            InputHeight: from.1,
            OutputFrameRate: rate,
            OutputWidth: to.0,
            OutputHeight: to.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        unsafe {
            let en = g.vdev.CreateVideoProcessorEnumerator(&d)?;
            let vp = g.vdev.CreateVideoProcessor(&en, 0)?;
            let (i, o) = if to_yuv { (RGB, YUV) } else { (YUV, RGB) };
            g.vctx.VideoProcessorSetStreamColorSpace(&vp, 0, &i);
            g.vctx.VideoProcessorSetOutputColorSpace(&vp, &o);
            g.vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            Ok(Convert { en, vp })
        }
    }

    /// `src` içindeki `crop` alanını `dst` içindeki `place` alanına çizer.
    /// `only`: alanın dışına dokunmaz, yoksa siyaha boyar.
    pub fn run(
        &self,
        g: &Gpu,
        src: (&ID3D11Texture2D, u32),
        crop: RECT,
        dst: &ID3D11Texture2D,
        place: RECT,
        only: bool,
    ) -> Result<()> {
        unsafe {
            let id = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: src.1 },
                },
            };
            let od = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let (mut iv, mut ov) = (None, None);
            g.vdev.CreateVideoProcessorInputView(src.0, &self.en, &id, Some(&mut iv))?;
            g.vdev.CreateVideoProcessorOutputView(dst, &self.en, &od, Some(&mut ov))?;
            g.vctx.VideoProcessorSetOutputTargetRect(&self.vp, only, only.then_some(&place as *const _));
            g.vctx.VideoProcessorSetStreamSourceRect(&self.vp, 0, true, Some(&crop));
            g.vctx.VideoProcessorSetStreamDestRect(&self.vp, 0, true, Some(&place));
            let mut s = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(iv),
                ..Default::default()
            }];
            let r = g.vctx.VideoProcessorBlt(&self.vp, &ov.unwrap(), 0, &s);
            ManuallyDrop::drop(&mut s[0].pInputSurface);
            r
        }
    }
}

/// Yakalanan tek kare. Yaşadığı sürece görüntü belleği ona aittir.
pub struct Frame {
    _keep: Direct3D11CaptureFrame,
    pub tex: ID3D11Texture2D,
    pub size: (u32, u32),
    /// Dokunun boyutu; pencere bunun sol üstündedir.
    mem: (u32, u32),
    /// Windows'un kareyi çizdiği an (`clock` birimi).
    pub at: i64,
}

pub struct Capture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    device: IDirect3DDevice,
    wake: Receiver<()>,
    /// Ayrılan bellek. Pencereden büyük olabilir: boyutlandırılırken yeniden ayrılıp kare kaybedilmez.
    room: SizeInt32,
}

impl Capture {
    /// `room`: en az bu kadar yer ayrılır.
    pub fn new(g: &Gpu, hwnd: isize, room: (u32, u32)) -> Result<Capture> {
        unsafe {
            let device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&g.dev.cast::<IDXGIDevice>()?)?.cast()?;
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = interop.CreateForWindow(HWND(hwnd as _))?;
            let size = item.Size()?;
            let room = SizeInt32 { Width: size.Width.max(room.0 as i32), Height: size.Height.max(room.1 as i32) };
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                3,
                room,
            )?;
            let (tx, wake) = sync_channel(1);
            pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
                let _ = tx.try_send(());
                Ok(())
            }))?;
            let session = pool.CreateCaptureSession(&item)?;
            let _ = session.SetIsCursorCaptureEnabled(false); // imleci izleyen PC çizer
            let _ = session.SetIsBorderRequired(false);
            session.StartCapture()?;
            Ok(Capture { pool, session, device, wake, room })
        }
    }

    /// En yeni kareyi verir, birikmiş eskileri atar. Pencere değişmediyse `None`.
    pub fn next(&mut self, wait: Duration) -> Result<Option<Frame>> {
        let until = Instant::now() + wait;
        loop {
            let mut last = None;
            while let Ok(f) = self.pool.TryGetNextFrame() {
                last = Some(f);
            }
            if let Some(f) = last {
                let s = f.ContentSize()?;
                if s.Width <= 0 || s.Height <= 0 {
                    continue;
                }
                if s.Width > self.room.Width || s.Height > self.room.Height {
                    drop(f);
                    self.room = SizeInt32 { Width: s.Width.max(self.room.Width), Height: s.Height.max(self.room.Height) };
                    self.pool.Recreate(&self.device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 3, self.room)?;
                    continue;
                }
                let access: IDirect3DDxgiInterfaceAccess = f.Surface()?.cast()?;
                let tex: ID3D11Texture2D = unsafe { access.GetInterface()? };
                let mut d = D3D11_TEXTURE2D_DESC::default();
                unsafe { tex.GetDesc(&mut d) };
                return Ok(Some(Frame {
                    tex,
                    mem: (d.Width, d.Height),
                    size: (s.Width as u32, s.Height as u32),
                    at: f.SystemRelativeTime()?.Duration,
                    _keep: f,
                }));
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || self.wake.recv_timeout(left).is_err() {
                return Ok(None);
            }
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

const RING: usize = 5;

/// Ekran kartının H.264 sıkıştırıcısı, bekletmeden bir kare girip bir kare çıkacak ayarda.
pub struct Encoder {
    t: IMFTransform,
    events: IMFMediaEventGenerator,
    api: ICodecAPI,
    ring: Vec<ID3D11Texture2D>,
    at: usize,
    /// Pencere boyutu değişince yalnızca bu yenilenir, sıkıştırıcı durmaz.
    conv: Option<((u32, u32), Convert)>,
    /// Üste çizilen küçük pencereler için, boyutlarına göre.
    small: Vec<((u32, u32), Convert)>,
    /// Sıkıştırılan alan; pencere bunun sol üstüne çizilir, daha küçük olabilir.
    pub size: (u32, u32),
    header: Vec<u8>,
    needs: u32,
    frame: i64,
    pub name: String,
}

pub struct Packet {
    pub key: bool,
    pub data: Vec<u8>,
}

fn pair(a: u32, b: u32) -> u64 {
    (a as u64) << 32 | b as u64
}

/// Karede SPS (yayın başlığı) var mı?
fn has_sps(d: &[u8]) -> bool {
    d.windows(4).take(256).any(|w| w[..3] == [0, 0, 1] && w[3] & 0x1f == 7)
}

impl Encoder {
    pub fn new(g: &Gpu, src: (u32, u32), bitrate: u32) -> Result<Encoder> {
        let size = ((src.0 & !1).max(2), (src.1 & !1).max(2));
        unsafe {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.unwrap();
            let luid = std::slice::from_raw_parts(&g.luid as *const LUID as *const u8, size_of::<LUID>());
            attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, luid)?;
            let out = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
            let (mut list, mut n) = (std::ptr::null_mut(), 0);
            let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
            MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, flags, None, Some(&out), &attrs, &mut list, &mut n)?;
            let found: Vec<Option<IMFActivate>> = (0..n as usize).map(|i| list.add(i).read()).collect();
            CoTaskMemFree(Some(list as *const _));
            let act = found.into_iter().flatten().next().ok_or_else(|| fail(t("ekran kartında H.264 sıkıştırıcı yok", "the graphics card has no H.264 encoder")))?;
            let (mut p, mut len) = (windows::core::PWSTR::null(), 0);
            let name = match act.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut p, &mut len) {
                Ok(()) => {
                    let s = p.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(p.0 as *const _));
                    s
                }
                Err(_) => String::new(),
            };
            let t: IMFTransform = act.ActivateObject()?;
            t.GetAttributes()?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            t.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, g.mgr.as_raw() as usize)?;
            let api: ICodecAPI = t.cast()?;
            let set = |id: &GUID, v: VARIANT| {
                let _ = api.SetValue(id, &v);
            };
            set(&CODECAPI_AVLowLatencyMode, true.into());
            set(&CODECAPI_AVEncCommonRateControlMode, (eAVEncCommonRateControlMode_CBR.0 as u32).into());
            set(&CODECAPI_AVEncCommonMeanBitRate, bitrate.into());
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
            set(&CODECAPI_AVEncMPVGOPSize, 0xffff_u32.into()); // anahtar kare yalnızca istenince

            let base = |sub: &GUID| -> Result<IMFMediaType> {
                let m = MFCreateMediaType()?;
                m.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                m.SetGUID(&MF_MT_SUBTYPE, sub)?;
                m.SetUINT64(&MF_MT_FRAME_SIZE, pair(size.0, size.1))?;
                m.SetUINT64(&MF_MT_FRAME_RATE, pair(60, 1))?;
                m.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
                m.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                Ok(m)
            };
            let o = base(&MFVideoFormat_H264)?;
            o.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            o.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            o.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            o.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            t.SetOutputType(0, &o, 0)?;
            t.SetInputType(0, &base(&MFVideoFormat_NV12)?, 0)?;
            let mut header = Vec::new();
            if let Ok(o) = t.GetOutputCurrentType(0) {
                if let Ok(n) = o.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                    header = vec![0; n as usize];
                    let _ = o.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None);
                }
            }
            t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            t.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let ring = (0..RING)
                .map(|_| g.texture(size.0, size.1, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET))
                .collect::<Result<_>>()?;
            Ok(Encoder {
                events: t.cast()?,
                api,
                t,
                ring,
                at: 0,
                conv: None,
                small: vec![],
                size,
                header,
                needs: 0,
                frame: 0,
                name,
            })
        }
    }

    /// Kareyi ve üzerindeki küçük pencereleri (yerleriyle) sıkıştırılacak belleğe çizer.
    pub fn load(&mut self, g: &Gpu, f: &Frame, top: &[(&Frame, (i32, i32))]) -> Result<()> {
        self.at = (self.at + 1) % RING;
        if self.conv.as_ref().is_none_or(|c| c.0 != f.mem) {
            self.conv = Some((f.mem, Convert::new(g, f.mem, self.size, true)?));
        }
        let all = whole((f.size.0 & !1, f.size.1 & !1));
        self.conv.as_ref().unwrap().1.run(g, (&f.tex, 0), all, &self.ring[self.at], all, false)?;
        self.small.retain(|s| top.iter().any(|t| t.0.mem == s.0));
        for (f, at) in top {
            let Some((crop, place)) = overlap(f.size, *at, self.size) else { continue };
            if !self.small.iter().any(|s| s.0 == f.mem) {
                self.small.push((f.mem, Convert::new(g, f.mem, self.size, true)?));
            }
            let c = &self.small.iter().find(|s| s.0 == f.mem).unwrap().1;
            c.run(g, (&f.tex, 0), crop, &self.ring[self.at], place, true)?;
        }
        Ok(())
    }

    /// Görüntü kalitesini yayın sürerken değiştirir.
    pub fn set_rate(&self, bps: u32) {
        let _ = unsafe { self.api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &bps.into()) };
    }

    /// Bir olay gelene kadar kısa süre bekler. `true`: çıktı hazır.
    fn event(&mut self, until: Instant) -> Result<Option<bool>> {
        loop {
            match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => match MF_EVENT_TYPE(unsafe { e.GetType()? } as i32) {
                    METransformNeedInput => {
                        self.needs += 1;
                        return Ok(Some(false));
                    }
                    METransformHaveOutput => return Ok(Some(true)),
                    _ => {}
                },
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    if Instant::now() > until {
                        return Ok(None);
                    }
                    std::thread::sleep(Duration::from_micros(300));
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn output(&mut self) -> Result<Option<Packet>> {
        unsafe {
            let info = self.t.GetOutputStreamInfo(0)?;
            let mut b = [MFT_OUTPUT_DATA_BUFFER::default()];
            if info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32 == 0 {
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(1 << 20))?)?;
                b[0].pSample = ManuallyDrop::new(Some(s));
            }
            let mut st = 0;
            let r = self.t.ProcessOutput(0, &mut b, &mut st);
            let s = ManuallyDrop::take(&mut b[0].pSample);
            ManuallyDrop::drop(&mut b[0].pEvents);
            match r {
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let ty = self.t.GetOutputAvailableType(0, 0)?;
                    self.t.SetOutputType(0, &ty, 0)?;
                    return Ok(None);
                }
                r => r?,
            }
            let Some(s) = s else { return Ok(None) };
            let key = s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            let data = bytes(&s)?;
            let data = if key && !has_sps(&data) { [&self.header[..], &data].concat() } else { data };
            Ok(Some(Packet { key, data }))
        }
    }

    /// Son yüklenen kareyi sıkıştırır.
    pub fn encode(&mut self, key: bool) -> Result<Option<Packet>> {
        let until = Instant::now() + Duration::from_millis(200);
        while self.needs == 0 {
            match self.event(until)? {
                Some(true) => drop(self.output()?),
                Some(false) => {}
                None => return Err(fail(t("sıkıştırıcı cevap vermiyor", "the encoder is not responding"))),
            }
        }
        unsafe {
            if key {
                let _ = self.api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &1u32.into());
            }
            let b = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &self.ring[self.at], 0, false)?;
            b.SetCurrentLength(b.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&b)?;
            s.SetSampleTime(self.frame * 166_667)?;
            s.SetSampleDuration(166_667)?;
            self.frame += 1;
            self.t.ProcessInput(0, &s, 0)?;
        }
        self.needs -= 1;
        let until = Instant::now() + Duration::from_millis(100);
        loop {
            match self.event(until)? {
                Some(true) => {
                    if let Some(p) = self.output()? {
                        return Ok(Some(p));
                    }
                }
                Some(false) => {}
                None => return Ok(None),
            }
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.t.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.t.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            if let Ok(s) = self.t.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
        }
    }
}

fn bytes(s: &IMFSample) -> Result<Vec<u8>> {
    unsafe {
        let b = s.ConvertToContiguousBuffer()?;
        let (mut p, mut n) = (std::ptr::null_mut(), 0);
        b.Lock(&mut p, None, Some(&mut n))?;
        let v = std::slice::from_raw_parts(p, n as usize).to_vec();
        b.Unlock()?;
        Ok(v)
    }
}

/// H.264 açıcı; görüntü ekran kartının belleğinde kalır.
pub struct Decoder {
    t: IMFTransform,
    frame: i64,
}

impl Decoder {
    pub fn new(g: &Gpu, size: (u32, u32)) -> Result<Decoder> {
        unsafe {
            let t: IMFTransform = CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
            t.GetAttributes()?.SetUINT32(&CODECAPI_AVLowLatencyMode, 1)?;
            t.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, g.mgr.as_raw() as usize)?;
            let m = MFCreateMediaType()?;
            m.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            m.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            m.SetUINT64(&MF_MT_FRAME_SIZE, pair(size.0, size.1))?;
            t.SetInputType(0, &m, 0)?;
            let d = Decoder { t, frame: 0 };
            d.pick_output()?;
            d.t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            Ok(d)
        }
    }

    fn pick_output(&self) -> Result<()> {
        unsafe {
            for i in 0.. {
                let ty = self.t.GetOutputAvailableType(0, i)?;
                if ty.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    return self.t.SetOutputType(0, &ty, 0);
                }
            }
        }
        Ok(())
    }

    /// Kareyi açar ve hazır olan her görüntü için `show` çağırır.
    pub fn decode(&mut self, data: &[u8], mut show: impl FnMut(&ID3D11Texture2D, u32) -> Result<()>) -> Result<u32> {
        unsafe {
            let b = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut p = std::ptr::null_mut();
            b.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
            b.Unlock()?;
            b.SetCurrentLength(data.len() as u32)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&b)?;
            s.SetSampleTime(self.frame * 166_667)?;
            self.frame += 1;
            self.t.ProcessInput(0, &s, 0)?;
            let mut shown = 0;
            loop {
                let mut b = [MFT_OUTPUT_DATA_BUFFER::default()];
                let mut st = 0;
                let r = self.t.ProcessOutput(0, &mut b, &mut st);
                let s = ManuallyDrop::take(&mut b[0].pSample);
                ManuallyDrop::drop(&mut b[0].pEvents);
                match r {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(shown),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.pick_output()?;
                        continue;
                    }
                    Err(e) => return Err(e),
                }
                let Some(s) = s else { continue };
                let d: IMFDXGIBuffer = s.GetBufferByIndex(0)?.cast()?;
                let mut tex: Option<ID3D11Texture2D> = None;
                d.GetResource(&ID3D11Texture2D::IID, &mut tex as *mut _ as *mut _)?;
                show(&tex.unwrap(), d.GetSubresourceIndex()?)?;
                shown += 1;
            }
        }
    }
}

/// Görüntünün çizildiği pencere yüzeyi.
pub struct Screen {
    chain: IDXGISwapChain1,
    pub size: (u32, u32),
    /// Son görüntü ve belleğinin boyutu: pencere boyutlanınca yeni kare beklemeden çizilir.
    keep: Option<(ID3D11Texture2D, (u32, u32))>,
    video: (u32, u32),
    conv: Option<Convert>,
}

impl Screen {
    pub fn new(g: &Gpu, hwnd: isize, size: (u32, u32)) -> Result<Screen> {
        unsafe {
            let f: IDXGIFactory2 = g.dev.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
            let d = DXGI_SWAP_CHAIN_DESC1 {
                Width: size.0,
                Height: size.1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_NONE, // boyutlandırırken yazılar esneyip titremesin
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            let chain = f.CreateSwapChainForHwnd(&g.dev, HWND(hwnd as _), &d, None, None)?;
            Ok(Screen { chain, size, keep: None, video: (0, 0), conv: None })
        }
    }

    /// Yeni görüntüyü alıp çizer. `zoom`: görüntünün ekrandaki ölçeği.
    pub fn show(
        &mut self, g: &Gpu, tex: &ID3D11Texture2D, slice: u32, video: (u32, u32), win: (u32, u32), zoom: f32,
    ) -> Result<()> {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut d) };
        let mem = (d.Width, d.Height);
        if self.keep.as_ref().is_none_or(|k| k.1 != mem) {
            self.keep = Some((g.texture(mem.0, mem.1, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET)?, mem));
            self.conv = None;
        }
        unsafe { g.ctx.CopySubresourceRegion(&self.keep.as_ref().unwrap().0, 0, 0, 0, 0, tex, slice, None) };
        self.video = video;
        self.draw(g, win, zoom)
    }

    /// Son görüntüyü pencerenin şimdiki boyutunda çizer.
    pub fn draw(&mut self, g: &Gpu, win: (u32, u32), zoom: f32) -> Result<()> {
        let Some((tex, mem)) = &self.keep else { return Ok(()) };
        if win != self.size && win.0 > 0 && win.1 > 0 {
            unsafe { self.chain.ResizeBuffers(0, win.0, win.1, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))? };
            self.size = win;
            self.conv = None;
        }
        if self.conv.is_none() {
            self.conv = Some(Convert::new(g, *mem, self.size, false)?);
        }
        let (crop, place) = put(self.video, self.size, zoom);
        unsafe {
            let back: ID3D11Texture2D = self.chain.GetBuffer(0)?;
            self.conv.as_ref().unwrap().run(g, (tex, 0), crop, &back, place, false)?;
            self.chain.Present(0, DXGI_PRESENT(0)).ok()
        }
    }
}
fn whole(s: (u32, u32)) -> RECT {
    RECT { left: 0, top: 0, right: s.0 as i32, bottom: s.1 as i32 }
}

/// `at` noktasındaki küçük pencerenin görüntüye sığan parçası: (kaynaktan, hedefe).
/// Renk biçimi iki pikselde bir renk tuttuğu için hedef çift sayılara oturur.
fn overlap(s: (u32, u32), at: (i32, i32), into: (u32, u32)) -> Option<(RECT, RECT)> {
    let up = |v: i32| (v + 1) & !1;
    let (l, t) = (up(at.0.max(0)), up(at.1.max(0)));
    let r = (at.0 + s.0 as i32).min(into.0 as i32) & !1;
    let b = (at.1 + s.1 as i32).min(into.1 as i32) & !1;
    let crop = RECT { left: l - at.0, top: t - at.1, right: r - at.0, bottom: b - at.1 };
    (r > l && b > t).then_some((crop, RECT { left: l, top: t, right: r, bottom: b }))
}

/// Görüntünün (hangi parçası, pencerenin neresine). Boyutlar uyuyorsa tam doldurur; pencere
/// boyutlandırılırken görüntü biraz geriden gelir, o sırada esnetilmeden sol üstte durur.
fn put(v: (u32, u32), w: (u32, u32), zoom: f32) -> (RECT, RECT) {
    let full = ((v.0 as f32 * zoom).round() as u32, (v.1 as f32 * zoom).round() as u32);
    if full.0.abs_diff(w.0) <= 2 && full.1.abs_diff(w.1) <= 2 {
        return (whole(v), whole(w));
    }
    let to = (full.0.min(w.0).max(2), full.1.min(w.1).max(2));
    let from = |a: u32, all: u32| ((a as f32 / zoom).round() as u32).clamp(2, all.max(2));
    (whole((from(to.0, v.0), from(to.1, v.1))), whole(to))
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::c_void;

    #[test]
    fn picture_is_never_stretched_while_resizing() {
        assert_eq!(put((800, 600), (800, 600), 1.0), (whole((800, 600)), whole((800, 600))));
        assert_eq!(put((800, 600), (801, 599), 1.0), (whole((800, 600)), whole((801, 599))));
        assert_eq!(put((800, 600), (900, 500), 1.0), (whole((800, 500)), whole((800, 500))));
        assert_eq!(put((2000, 1000), (800, 700), 0.5), (whole((1600, 1000)), whole((800, 500))));
    }
    #[test]
    fn menus_are_clipped_to_the_window() {
        let q = |left, top, right, bottom| RECT { left, top, right, bottom };
        assert_eq!(overlap((100, 50), (10, 20), (800, 600)), Some((q(0, 0, 100, 50), q(10, 20, 110, 70))));
        assert_eq!(overlap((100, 50), (-11, 580), (800, 600)), Some((q(11, 0, 99, 20), q(0, 580, 88, 600))));
        assert_eq!(overlap((100, 50), (900, 0), (800, 600)), None);
    }

    #[test]
    fn finds_stream_header() {
        assert!(has_sps(&[0, 0, 0, 1, 0x09, 0x10, 0, 0, 0, 1, 0x67, 1]));
        assert!(!has_sps(&[0, 0, 0, 1, 0x65, 1, 2, 3]));
    }

    /// Ortalama parlaklık ve saniyede kare: pencere görünmezken yakalama sürüyor mu?
    /// YANYANA_PENCERE: denenecek pencerenin numarası.
    #[test]
    #[ignore]
    fn capture_while_hidden() {
        use windows_sys::Win32::UI::WindowsAndMessaging as wm;
        let h: isize = std::env::var("YANYANA_PENCERE").unwrap().parse().unwrap();
        init_thread();
        let g = Gpu::new().unwrap();
        let ctx = unsafe { g.dev.GetImmediateContext().unwrap() };
        let measure = |name: &str| {
            let mut c = Capture::new(&g, h, (0, 0)).unwrap();
            let (t, mut n, mut light) = (Instant::now(), 0, 0u64);
            while t.elapsed() < Duration::from_secs(2) {
                let Some(f) = c.next(Duration::from_millis(100)).unwrap() else { continue };
                n += 1;
                let mut d = D3D11_TEXTURE2D_DESC::default();
                unsafe { f.tex.GetDesc(&mut d) };
                d.Usage = D3D11_USAGE_STAGING;
                d.BindFlags = 0;
                d.MiscFlags = 0;
                d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                let mut s = None;
                unsafe {
                    g.dev.CreateTexture2D(&d, None, Some(&mut s)).unwrap();
                    let s = s.unwrap();
                    ctx.CopyResource(&s, &f.tex);
                    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                    ctx.Map(&s, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
                    let row = (d.Height / 2 * m.RowPitch) as usize;
                    let px = std::slice::from_raw_parts((m.pData as *const u8).add(row), d.Width as usize * 4);
                    light = px.iter().map(|b| *b as u64).sum::<u64>() / px.len() as u64;
                    ctx.Unmap(&s, 0);
                }
            }
            println!("SONUC {name}: {} kare/sn, parlaklık {light}", n / 2);
        };
        let hw = h as *mut c_void;
        measure("normal");
        unsafe {
            let ex = wm::GetWindowLongPtrW(hw, wm::GWL_EXSTYLE);
            wm::SetWindowLongPtrW(hw, wm::GWL_EXSTYLE, ex | (wm::WS_EX_LAYERED | wm::WS_EX_TRANSPARENT) as isize);
            wm::SetLayeredWindowAttributes(hw, 0, 1, wm::LWA_ALPHA);
            measure("görünmez");
            wm::SetLayeredWindowAttributes(hw, 0, 255, wm::LWA_ALPHA);
            wm::SetWindowLongPtrW(hw, wm::GWL_EXSTYLE, ex);
        }
    }

    /// Sıkıştırıcının açılma süresi: ilk kez, sonra, ve biri açık tutulurken.
    #[test]
    #[ignore]
    fn encoder_start_time() {
        init_thread();
        let time = |name: &str, size| {
            let t = Instant::now();
            let g = Gpu::new().unwrap();
            let a = t.elapsed().as_millis();
            let e = Encoder::new(&g, size, 25_000_000).unwrap();
            println!("SONUC {name}: kart {a} ms, toplam {} ms", t.elapsed().as_millis());
            (g, e)
        };
        drop(time("ilk", (1280, 720)));
        drop(time("ikinci", (1280, 720)));
        let keep = time("üçüncü (açık kalacak)", (640, 480));
        drop(time("biri açıkken", (1280, 720)));
        drop(time("biri açıkken, başka boyut", (1602, 940)));
        drop(keep);
    }
}