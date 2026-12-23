//! Native operator recording. COM, D3D, capture and the MP4 sinks all live on
//! one recording thread. No observation handles or window affinities are used.

use std::{
    ffi::{CStr, c_void},
    fs, io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use tokio::sync::watch;
use windows_sys::{
    Win32::{
        Foundation::{FreeLibrary, HMODULE, POINT},
        Graphics::Gdi::*,
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
            LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
        },
    },
    core::{GUID, IInspectable_Vtbl, IUnknown_Vtbl, w},
};

use super::{
    ActiveRecordingSession, RecordingBackend, RecordingError, RecordingErrorCode as Code,
    RecordingOutcome, RecordingStartRequest, RecordingState as State, RecordingStatus,
    audio::{AudioMixer, MIX_RATE_HZ, timestamp_ns},
};
use crate::{
    audio::AudioTap,
    config::RecordingSettings,
    desktop::{Rect, win32},
    overlay::hud_snapshot::{self, HudSnapshot},
};

type Result<T> = std::result::Result<T, RecordingError>;
type Raw = *mut c_void;
type Out = *mut Raw;
type Key = *const GUID;
type Action = unsafe extern "system" fn(Raw) -> i32;
type Get = unsafe extern "system" fn(Raw, Out) -> i32;
const FPS: u32 = 30;
const SECOND: i64 = 10_000_000; // MF times are in 100 ns units.

fn unavailable(e: impl ToString) -> RecordingError {
    RecordingError::new(Code::Unavailable, e.to_string())
}

fn check(hr: i32, operation: &str) -> Result<()> {
    if hr >= 0 {
        return Ok(());
    }
    let code = match hr as u32 {
        0x80070005 => Code::PermissionDenied,
        0x80070070 | 0x80030070 => Code::DiskFull,
        _ => Code::EncoderFailed,
    };
    Err(RecordingError::new(
        code,
        format!("{operation} failed ({hr:#010x})"),
    ))
}

struct Library(HMODULE);
impl Library {
    fn load(name: *const u16) -> Result<Self> {
        let handle = unsafe { LoadLibraryExW(name, null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if handle.is_null() {
            return Err(unavailable(io::Error::last_os_error()));
        }
        Ok(Self(handle))
    }

    // The caller supplies the exact ABI of a named system export and retains
    // the library until all calls and COM objects from that export are done.
    unsafe fn symbol<T: Copy>(&self, name: &CStr) -> Result<T> {
        let address = unsafe { GetProcAddress(self.0, name.as_ptr().cast()) }.ok_or_else(|| {
            unavailable(format!("Missing Windows export {}", name.to_string_lossy()))
        })?;
        Ok(unsafe { std::mem::transmute_copy(&address) })
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        unsafe {
            FreeLibrary(self.0);
        }
    }
}

// Each non-null interface owns one reference. Only the used prefix of each
// vtable is declared below. Skipped slots are pointer-sized on both ABIs.
struct Com<V>(Raw, std::marker::PhantomData<V>);

impl<V> Com<V> {
    fn new(name: &str, get: impl FnOnce(Out) -> i32) -> Result<Self> {
        let mut p = null_mut();
        check(get(&mut p), name)?;
        if p.is_null() {
            return Err(unavailable(format!("{name} returned no interface")));
        }
        Ok(Self(p, std::marker::PhantomData))
    }

    fn v(&self) -> &V {
        unsafe { &**self.0.cast::<*const V>() }
    }

    fn query<T>(&self, iid: GUID) -> Result<Com<T>> {
        let base = unsafe { &**self.0.cast::<*const IUnknown_Vtbl>() };
        Com::new("QueryInterface", |out| unsafe {
            (base.QueryInterface)(self.0, &iid, out)
        })
    }
}

impl<V> Drop for Com<V> {
    fn drop(&mut self) {
        unsafe {
            ((**self.0.cast::<*const IUnknown_Vtbl>()).Release)(self.0);
        }
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

// mfobjects.h, mfreadwrite.h and mftransform.h
#[repr(C)]
struct Attributes {
    base: IUnknown_Vtbl,
    get_item_to_guid: [usize; 8],
    string_length: unsafe extern "system" fn(Raw, Key, *mut u32) -> i32,
    get_string_to_delete_all: [usize; 9],
    set_u32: unsafe extern "system" fn(Raw, Key, u32) -> i32,
    set_u64: unsafe extern "system" fn(Raw, Key, u64) -> i32,
    set_double: usize,
    set_guid: unsafe extern "system" fn(Raw, Key, Key) -> i32,
    remaining: [usize; 8],
}

#[repr(C)]
struct Sample {
    attributes: Attributes,
    flags_and_time: [usize; 3],
    set_time: unsafe extern "system" fn(Raw, i64) -> i32,
    duration: usize,
    set_duration: unsafe extern "system" fn(Raw, i64) -> i32,
    buffers: [usize; 3],
    add_buffer: unsafe extern "system" fn(Raw, Raw) -> i32,
}

#[repr(C)]
struct Buffer {
    base: IUnknown_Vtbl,
    lock: unsafe extern "system" fn(Raw, *mut *mut u8, *mut u32, *mut u32) -> i32,
    unlock: Action,
    length: usize,
    set_length: unsafe extern "system" fn(Raw, u32) -> i32,
}

#[repr(C)]
struct Writer {
    base: IUnknown_Vtbl,
    add: unsafe extern "system" fn(Raw, Raw, *mut u32) -> i32,
    set_input: unsafe extern "system" fn(Raw, u32, Raw, Raw) -> i32,
    begin: Action,
    write: unsafe extern "system" fn(Raw, u32, Raw) -> i32,
    tick_to_flush: [usize; 4],
    finalize: Action,
    service_and_stats: [usize; 2],
}

#[repr(C)]
struct WriterEx {
    base: Writer,
    transform: unsafe extern "system" fn(Raw, u32, u32, *mut GUID, Out) -> i32,
}

#[repr(C)]
struct Transform {
    base: IUnknown_Vtbl,
    stream_info: [usize; 5],
    attributes: Get,
}

#[repr(C)]
struct Reader {
    base: IUnknown_Vtbl,
    selections_and_native: [usize; 3],
    current: unsafe extern "system" fn(Raw, u32, Out) -> i32,
    set_type_and_position: [usize; 2],
    read: unsafe extern "system" fn(Raw, u32, u32, *mut u32, *mut u32, *mut i64, Out) -> i32,
}

struct Mf {
    _plat: Library,
    _rw: Library,
    shutdown: unsafe extern "system" fn() -> i32,
    media_type: unsafe extern "system" fn(Out) -> i32,
    attributes: unsafe extern "system" fn(Out, u32) -> i32,
    buffer: unsafe extern "system" fn(u32, Out) -> i32,
    sample: unsafe extern "system" fn(Out) -> i32,
    writer: unsafe extern "system" fn(*const u16, Raw, Raw, Out) -> i32,
    reader: unsafe extern "system" fn(*const u16, Raw, Out) -> i32,
}

impl Mf {
    fn load() -> Result<Self> {
        let plat = Library::load(w!("mfplat.dll"))?;
        let rw = Library::load(w!("mfreadwrite.dll"))?;
        unsafe {
            let startup: unsafe extern "system" fn(u32, u32) -> i32 = plat.symbol(c"MFStartup")?;
            let shutdown = plat.symbol(c"MFShutdown")?;
            Ok(Self {
                media_type: plat.symbol(c"MFCreateMediaType")?,
                attributes: plat.symbol(c"MFCreateAttributes")?,
                buffer: plat.symbol(c"MFCreateMemoryBuffer")?,
                sample: plat.symbol(c"MFCreateSample")?,
                writer: rw.symbol(c"MFCreateSinkWriterFromURL")?,
                reader: rw.symbol(c"MFCreateSourceReaderFromURL")?,
                // Pair shutdown only with a successful MFStartup.
                shutdown: {
                    check(startup(0x00020070, 0), "MFStartup")?;
                    shutdown
                },
                _plat: plat,
                _rw: rw,
            })
        }
    }

    fn writer(&self, path: &Path, hardware: bool) -> Result<Com<Writer>> {
        let attrs = Com::<Attributes>::new("MFCreateAttributes", |out| unsafe {
            (self.attributes)(out, 1)
        })?;
        attrs.set(0xa634a91c_822b_41b9_a494_4de4643612b0, u32::from(hardware))?;
        Com::new("MFCreateSinkWriterFromURL", |out| unsafe {
            (self.writer)(wide(path).as_ptr(), null_mut(), attrs.0, out)
        })
    }

    fn format(&self, major: u32, subtype: u32) -> Result<Com<Attributes>> {
        let media =
            Com::<Attributes>::new("MFCreateMediaType", |out| unsafe { (self.media_type)(out) })?;
        for (key, value) in [
            (0x48eba18e_f8c9_4687_bf11_0a74c9f96a8f, major),
            (0xf7e34c9a_42e8_4714_b74b_cb29d72c35e5, subtype),
        ] {
            let value =
                GUID::from_u128((u128::from(value) << 96) | 0x0000_0010_8000_00aa_0038_9b71);
            check(
                unsafe { (media.v().set_guid)(media.0, &GUID::from_u128(key), &value) },
                "SetGUID",
            )?;
        }
        Ok(media)
    }

    fn video(&self, area: Rect, compressed: bool) -> Result<Com<Attributes>> {
        // MFMediaType_Video / MFVideoFormat_H264 or RGB32 (top-down BGRA).
        let format = self.format(0x73646976, if compressed { 0x34363248 } else { 22 })?;
        format.pair(
            0x1652c33d_d6b2_4012_b834_72030849a37d,
            area.width,
            area.height,
        )?;
        format.pair(0xc459a2e8_3d2c_4e44_b132_fee5156c7bb0, FPS, 1)?;
        format.pair(0xc6376a1e_8d0a_4027_be45_6d9a0ad39bb6, 1, 1)?;
        format.set(0xe2724bb8_e676_4806_b4b2_a8d6efb44ccd, 2)?; // progressive
        if compressed {
            format.set(
                0x20332624_fb0d_4d9e_bd0d_cbf6786c102e,
                (area.width * area.height * 3).clamp(2_000_000, 24_000_000),
            )?;
        } else {
            format.set(0x644b4e48_1e02_4516_b0eb_c01ca9d49ac6, area.width * 4)?;
        }
        Ok(format)
    }

    fn audio(&self, compressed: bool) -> Result<Com<Attributes>> {
        let format = self.format(0x73647561, if compressed { 0x1610 } else { 1 })?;
        format.set(0x37e48bf5_645e_4c5b_89de_ada9e29b696a, 1)?; // mono
        format.set(0x5faeeae7_0290_4c31_9e8a_c534f68d9dba, MIX_RATE_HZ)?;
        format.set(0xf2deb57f_40fa_4764_aa33_ed4f2d1ff669, 16)?;
        format.set(
            0x1aab75c8_cfef_451c_ab95_ac034b8e1731,
            if compressed { 12_000 } else { MIX_RATE_HZ * 2 },
        )?;
        if !compressed {
            format.set(0x322de230_9eeb_43bd_ab7a_ff412251541d, 2)?; // PCM block alignment
        }
        Ok(format)
    }

    fn packet(
        &self,
        bytes: &[u8],
        pts: i64,
        duration: i64,
        hud: Option<(Rect, &HudSnapshot)>,
    ) -> Result<Com<Sample>> {
        let len = u32::try_from(bytes.len()).map_err(unavailable)?;
        let buffer = Com::<Buffer>::new("MFCreateMemoryBuffer", |out| unsafe {
            (self.buffer)(len, out)
        })?;
        let sample = Com::<Sample>::new("MFCreateSample", |out| unsafe { (self.sample)(out) })?;
        let mut data = null_mut();
        unsafe {
            check(
                (buffer.v().lock)(buffer.0, &mut data, null_mut(), null_mut()),
                "Lock",
            )?;
            // Composite into the sink's copy. A static WGC desktop can reuse
            // the clean source pixels while the HUD keeps animating.
            let dst = std::slice::from_raw_parts_mut(data, bytes.len());
            dst.copy_from_slice(bytes);
            if let Some((area, hud)) = hud {
                hud_snapshot::composite(dst, area, hud);
            }
            check((buffer.v().unlock)(buffer.0), "Unlock")?;
            check((buffer.v().set_length)(buffer.0, len), "SetCurrentLength")?;
            check((sample.v().add_buffer)(sample.0, buffer.0), "AddBuffer")?;
            check((sample.v().set_time)(sample.0, pts), "SetSampleTime")?;
            check(
                (sample.v().set_duration)(sample.0, duration),
                "SetSampleDuration",
            )?;
        }
        Ok(sample)
    }
}

impl Drop for Mf {
    fn drop(&mut self) {
        unsafe {
            (self.shutdown)();
        }
    }
}

impl Com<Attributes> {
    fn set(&self, key: u128, value: u32) -> Result<()> {
        check(
            unsafe { (self.v().set_u32)(self.0, &GUID::from_u128(key), value) },
            "SetUINT32",
        )
    }

    fn pair(&self, key: u128, hi: u32, lo: u32) -> Result<()> {
        let value = u64::from(hi) << 32 | u64::from(lo);
        check(
            unsafe { (self.v().set_u64)(self.0, &GUID::from_u128(key), value) },
            "SetUINT64",
        )
    }
}

impl Com<Writer> {
    fn stream(&self, output: &Com<Attributes>, input: &Com<Attributes>) -> Result<u32> {
        let mut stream = 0;
        unsafe {
            check((self.v().add)(self.0, output.0, &mut stream), "AddStream")?;
            check(
                (self.v().set_input)(self.0, stream, input.0, null_mut()),
                "SetInputMediaType",
            )?;
        }
        Ok(stream)
    }

    fn begin(&self) -> Result<()> {
        check(unsafe { (self.v().begin)(self.0) }, "BeginWriting")
    }

    fn write(&self, stream: u32, sample: &Com<Sample>) -> Result<()> {
        check(
            unsafe { (self.v().write)(self.0, stream, sample.0) },
            "WriteSample",
        )
    }

    fn finish(self) -> Result<()> {
        check(unsafe { (self.v().finalize)(self.0) }, "Finalize")
    }

    // Enabling hardware transforms is only a preference. Check the actual
    // video encoder, skipping color converters in the transform chain.
    fn acceleration(&self, stream: u32) -> Result<&'static str> {
        let ex = self.query::<WriterEx>(GUID::from_u128(0x588d72ab_5bc1_496a_8714_b70617141b25))?;
        let mut category = GUID::default();
        let video_encoder = GUID::from_u128(0xf79eac7d_e545_4387_bdee_d647d7bde42a);
        let mut index = 0;
        loop {
            let transform = Com::<Transform>::new("GetTransformForStream", |out| unsafe {
                (ex.v().transform)(ex.0, stream, index, &mut category, out)
            })?;
            if (
                category.data1,
                category.data2,
                category.data3,
                category.data4,
            ) != (
                video_encoder.data1,
                video_encoder.data2,
                video_encoder.data3,
                video_encoder.data4,
            ) {
                index += 1;
                continue;
            }
            let attrs = Com::<Attributes>::new("GetAttributes", |out| unsafe {
                (transform.v().attributes)(transform.0, out)
            })?;
            let hardware_url = GUID::from_u128(0x2fb866ac_b078_4942_ab6c_003d05cda674);
            let mut len = 0;
            let hr = unsafe { (attrs.v().string_length)(attrs.0, &hardware_url, &mut len) };
            if hr as u32 == 0xc00d36e6 {
                // MF_E_ATTRIBUTENOTFOUND
                return Ok("software fallback");
            }
            check(hr, "MFT_ENUM_HARDWARE_URL_Attribute")?;
            return Ok(if len != 0 { "hardware" } else { "unconfirmed" });
        }
    }
}

struct Sink {
    writer: Com<Writer>,
    stream: u32,
}

impl Sink {
    fn video(mf: &Mf, path: &Path, area: Rect, hardware: bool) -> Result<Self> {
        let writer = mf.writer(path, hardware)?;
        let stream = writer.stream(&mf.video(area, true)?, &mf.video(area, false)?)?;
        writer.begin()?;
        Ok(Self { writer, stream })
    }
}

// The set of MP4 streams is immutable after BeginWriting. Start a separate
// AAC track lazily, then interleave native compressed samples without another
// encode. The finished video remains intact if audio or muxing fails.
struct Sound {
    sink: Sink,
    first: u64,
}

impl Sound {
    fn start(mf: &Mf, path: &Path, first: u64) -> Result<Self> {
        let writer = mf.writer(path, false)?;
        let stream = writer.stream(&mf.audio(true)?, &mf.audio(false)?)?;
        writer.begin()?;
        Ok(Self {
            sink: Sink { writer, stream },
            first,
        })
    }

    fn write(&self, mf: &Mf, start: u64, pcm: &[i16]) -> Result<()> {
        let pts = sample_time(start - self.first);
        let end = sample_time(start - self.first + pcm.len() as u64);
        // WASAPI and MF both use native little-endian signed 16-bit PCM.
        let data = unsafe { std::slice::from_raw_parts(pcm.as_ptr().cast(), size_of_val(pcm)) };
        self.sink
            .writer
            .write(self.sink.stream, &mf.packet(data, pts, end - pts, None)?)
    }

    fn mux(self, mf: &Mf, video: &Path, audio: &Path, movie: &Path) -> Result<()> {
        self.sink.writer.finish()?;
        mux(mf, video, audio, sample_time(self.first), movie)?;
        fs::rename(movie, video).map_err(|e| RecordingError::new(Code::IoError, e.to_string()))
    }
}

fn sample_time(index: u64) -> i64 {
    (index * SECOND as u64 / u64::from(MIX_RATE_HZ)) as i64
}

struct Track {
    reader: Com<Reader>,
    stream: u32,
    offset: i64,
}

impl Track {
    fn open(mf: &Mf, writer: &Com<Writer>, path: &Path, offset: i64) -> Result<Self> {
        let reader = Com::<Reader>::new("MFCreateSourceReaderFromURL", |out| unsafe {
            (mf.reader)(wide(path).as_ptr(), null_mut(), out)
        })?;
        // Both inputs contain a single, already encoded stream.
        let format = Com::new("GetCurrentMediaType", |out| unsafe {
            (reader.v().current)(reader.0, 0, out)
        })?;
        let stream = writer.stream(&format, &format)?;
        Ok(Self {
            reader,
            stream,
            offset,
        })
    }

    fn next(&self) -> Result<Option<(i64, Com<Sample>)>> {
        loop {
            let (mut flags, mut time, mut ptr) = (0, 0, null_mut());
            check(
                unsafe {
                    (self.reader.v().read)(
                        self.reader.0,
                        0,
                        0,
                        null_mut(),
                        &mut flags,
                        &mut time,
                        &mut ptr,
                    )
                },
                "ReadSample",
            )?;
            if !ptr.is_null() {
                let sample = Com::<Sample>(ptr, std::marker::PhantomData);
                if self.offset != 0 {
                    time += self.offset;
                    check(
                        unsafe { (sample.v().set_time)(sample.0, time) },
                        "SetSampleTime",
                    )?;
                }
                return Ok(Some((time, sample)));
            }
            if flags & 1 != 0 {
                return Err(RecordingError::new(
                    Code::EncoderFailed,
                    "MP4 track read failed",
                ));
            }
            if flags & 2 != 0 {
                return Ok(None);
            } // MF_SOURCE_READERF_ENDOFSTREAM
        }
    }
}

fn mux(mf: &Mf, video: &Path, audio: &Path, offset: i64, movie: &Path) -> Result<()> {
    let writer = mf.writer(movie, false)?;
    let picture = Track::open(mf, &writer, video, 0)?;
    let sound = Track::open(mf, &writer, audio, offset)?;
    writer.begin()?;
    let (mut v, mut a) = (picture.next()?, sound.next()?);
    if v.is_none() || a.is_none() {
        return Err(RecordingError::new(
            Code::EncoderFailed,
            "Empty encoded MP4 track",
        ));
    }
    while v.is_some() || a.is_some() {
        let (track, pending) = match (&v, &a) {
            (Some((tv, _)), Some((ta, _))) if ta < tv => (&sound, &mut a),
            (Some(_), _) => (&picture, &mut v),
            _ => (&sound, &mut a),
        };
        writer.write(track.stream, &pending.as_ref().unwrap().1)?;
        *pending = track.next()?;
    }
    writer.finish()
}

// Windows.Graphics.Capture and D3D11. CreateFreeThreaded needs no dispatcher
// or event callbacks. Poll the two-frame pool at the recording cadence.
#[repr(C)]
#[derive(Clone, Copy, PartialEq)]
struct Size {
    width: i32,
    height: i32,
}

#[repr(C)]
struct ItemFactory {
    base: IUnknown_Vtbl,
    for_window: usize,
    for_monitor: unsafe extern "system" fn(Raw, HMONITOR, Key, Out) -> i32,
}

#[repr(C)]
struct PoolFactory {
    base: IInspectable_Vtbl,
    free_threaded: unsafe extern "system" fn(Raw, Raw, i32, i32, Size, Out) -> i32,
}

#[repr(C)]
struct Pool {
    base: IInspectable_Vtbl,
    recreate: usize,
    next: Get,
    events: [usize; 2],
    session: unsafe extern "system" fn(Raw, Raw, Out) -> i32,
}

#[repr(C)]
struct Frame {
    base: IInspectable_Vtbl,
    surface: Get,
    time: usize,
    size: unsafe extern "system" fn(Raw, *mut Size) -> i32,
}

#[repr(C)]
struct CaptureSession {
    base: IInspectable_Vtbl,
    start: Action,
}

#[repr(C)]
struct Closable {
    base: IInspectable_Vtbl,
    close: Action,
}

fn close<V>(object: &Com<V>) {
    if let Ok(c) = object.query::<Closable>(GUID::from_u128(0x30d5a829_7fa4_4026_83bb_d75bae4ea99e))
    {
        unsafe {
            (c.v().close)(c.0);
        }
    }
}

#[repr(C)]
struct DxgiAccess {
    base: IUnknown_Vtbl,
    interface: unsafe extern "system" fn(Raw, Key, Out) -> i32,
}

#[repr(C)]
struct TextureDesc {
    width: u32,
    height: u32,
    mip_levels: u32,
    array_size: u32,
    format: u32,
    sample: [u32; 2],
    usage: u32,
    bind: u32,
    cpu_access: u32,
    misc: u32,
}

#[repr(C)]
struct Device {
    base: IUnknown_Vtbl,
    buffer_and_texture_1d: [usize; 2],
    texture_2d: unsafe extern "system" fn(Raw, *const TextureDesc, Raw, Out) -> i32,
}

#[repr(C)]
#[derive(Default)]
struct Mapped {
    data: *const u8,
    pitch: u32,
    depth: u32,
}

#[repr(C)]
struct Context {
    device_child: [usize; 7],
    setters_and_draw: [usize; 7],
    map: unsafe extern "system" fn(Raw, Raw, u32, i32, u32, *mut Mapped) -> i32,
    unmap: unsafe extern "system" fn(Raw, Raw, u32),
    through_copy_subresource_region: [usize; 31],
    copy_resource: unsafe extern "system" fn(Raw, Raw, Raw),
}

struct WinRt {
    base: Library,
    uninitialize: unsafe extern "system" fn(),
}

impl WinRt {
    fn new() -> Result<Self> {
        let base = Library::load(w!("combase.dll"))?;
        unsafe {
            let init: unsafe extern "system" fn(u32) -> i32 = base.symbol(c"RoInitialize")?;
            let uninitialize = base.symbol(c"RoUninitialize")?;
            check(init(1), "RoInitialize")?;
            Ok(Self { base, uninitialize })
        }
    }

    fn factory<T>(&self, class: &str, iid: GUID) -> Result<Com<T>> {
        type CreateString = unsafe extern "system" fn(*const u16, u32, Out) -> i32;
        type Activate = unsafe extern "system" fn(Raw, Key, Out) -> i32;
        let name: Vec<_> = class.encode_utf16().collect();
        let mut string = null_mut();
        unsafe {
            let create: CreateString = self.base.symbol(c"WindowsCreateString")?;
            let delete: Action = self.base.symbol(c"WindowsDeleteString")?;
            let activate: Activate = self.base.symbol(c"RoGetActivationFactory")?;
            check(
                create(name.as_ptr(), name.len() as u32, &mut string),
                "WindowsCreateString",
            )?;
            let factory = Com::new(class, |out| activate(string, &iid, out));
            delete(string);
            factory
        }
    }
}

impl Drop for WinRt {
    fn drop(&mut self) {
        unsafe {
            (self.uninitialize)();
        }
    }
}

struct Wgc {
    session: Com<CaptureSession>,
    pool: Com<Pool>,
    staging: Com<IUnknown_Vtbl>,
    context: Com<Context>,
    size: Size,
    _d3d: Library,
    _rt: WinRt,
}

impl Drop for Wgc {
    fn drop(&mut self) {
        close(&self.session);
        close(&self.pool);
    }
}

impl Wgc {
    fn start(area: Rect, pixels: &mut [u8], include_hud: bool) -> Result<Self> {
        let rt = WinRt::new()?;
        let factory = rt.factory::<ItemFactory>(
            "Windows.Graphics.Capture.GraphicsCaptureItem",
            GUID::from_u128(0x3628e81b_3cac_4c60_b7f4_23ce0e0c3356),
        )?;
        let monitor = unsafe {
            MonitorFromPoint(
                POINT {
                    x: area.x,
                    y: area.y,
                },
                MONITOR_DEFAULTTONULL,
            )
        };
        let item_id = GUID::from_u128(0x79c3f95b_31f7_4ec2_a464_632ef5d30760);
        let item = Com::<IInspectable_Vtbl>::new("CreateForMonitor", |out| unsafe {
            (factory.v().for_monitor)(factory.0, monitor, &item_id, out)
        })?;

        type CreateDevice = unsafe extern "system" fn(
            Raw,
            i32,
            HMODULE,
            u32,
            *const i32,
            u32,
            u32,
            Out,
            *mut i32,
            Out,
        ) -> i32;
        let d3d = Library::load(w!("d3d11.dll"))?;
        let create: CreateDevice = unsafe { d3d.symbol(c"D3D11CreateDevice")? };
        let wrap: Get = unsafe { d3d.symbol(c"CreateDirect3D11DeviceFromDXGIDevice")? };
        let mut immediate = null_mut();
        let device = Com::<Device>::new("D3D11CreateDevice", |out| unsafe {
            // D3D_DRIVER_TYPE_HARDWARE, BGRA_SUPPORT, D3D11_SDK_VERSION
            create(
                null_mut(),
                1,
                null_mut(),
                32,
                null(),
                0,
                7,
                out,
                null_mut(),
                &mut immediate,
            )
        })?;
        let context = Com::<Context>(immediate, std::marker::PhantomData);
        let dxgi = device
            .query::<IUnknown_Vtbl>(GUID::from_u128(0x54ec77fa_1377_44e6_8c32_88fd5f44c84c))?;
        let inspectable =
            Com::<IInspectable_Vtbl>::new("CreateDirect3D11DeviceFromDXGIDevice", |out| unsafe {
                wrap(dxgi.0, out)
            })?;
        let direct = inspectable
            .query::<IInspectable_Vtbl>(GUID::from_u128(0xa37624ab_8d5f_4650_9d3e_9eae3d9bc670))?;
        const BGRA8: u32 = 87;
        let desc = TextureDesc {
            width: area.width,
            height: area.height,
            mip_levels: 1,
            array_size: 1,
            format: BGRA8,
            sample: [1, 0],
            usage: 3,
            bind: 0,
            cpu_access: 0x20000,
            misc: 0,
        };
        let staging = Com::new("CreateTexture2D", |out| unsafe {
            (device.v().texture_2d)(device.0, &desc, null_mut(), out)
        })?;
        let pools = rt.factory::<PoolFactory>(
            "Windows.Graphics.Capture.Direct3D11CaptureFramePool",
            GUID::from_u128(0x589b103f_6bbc_5df5_a991_02e28b3b66d5),
        )?;
        let size = Size {
            width: area.width as i32,
            height: area.height as i32,
        };
        let pool = Com::<Pool>::new("CreateFreeThreaded", |out| unsafe {
            (pools.v().free_threaded)(pools.0, direct.0, BGRA8 as i32, 2, size, out)
        })?;
        let session = Com::<CaptureSession>::new("CreateCaptureSession", |out| unsafe {
            (pool.v().session)(pool.0, item.0, out)
        })?;
        // Release creation interfaces before transferring the DLLs and
        // apartment guard to the capture, including on StartCapture failure.
        drop((pools, direct, inspectable, dxgi, device, item, factory));
        let capture = Self {
            session,
            pool,
            staging,
            context,
            size,
            _d3d: d3d,
            _rt: rt,
        };
        {
            let _guard = reserve_frame(include_hud)?;
            check(
                unsafe { (capture.session.v().start)(capture.session.0) },
                "StartCapture",
            )?;
        }
        let start = Instant::now();
        while !capture.read(pixels, include_hud)? {
            if start.elapsed() > Duration::from_secs(1) {
                return Err(unavailable("Windows Graphics Capture delivered no frames"));
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(capture)
    }

    fn read(&self, pixels: &mut [u8], include_hud: bool) -> Result<bool> {
        let _guard = reserve_frame(include_hud)?;
        let mut raw = null_mut();
        check(
            unsafe { (self.pool.v().next)(self.pool.0, &mut raw) },
            "TryGetNextFrame",
        )?;
        if raw.is_null() {
            return Ok(false);
        }
        let frame = Com::<Frame>(raw, std::marker::PhantomData);
        let mut size = self.size;
        check(
            unsafe { (frame.v().size)(frame.0, &mut size) },
            "ContentSize",
        )?;
        if size != self.size {
            return Err(unavailable("Monitor dimensions changed during recording"));
        }
        let surface = Com::<IInspectable_Vtbl>::new("Surface", |out| unsafe {
            (frame.v().surface)(frame.0, out)
        })?;
        let access =
            surface.query::<DxgiAccess>(GUID::from_u128(0xa9b3d012_3df2_4ee3_b8d1_8695f457d3c1))?;
        let texture_id = GUID::from_u128(0x6f15aaf2_d208_4e89_9ab4_489535d34f9c);
        let texture = Com::<IUnknown_Vtbl>::new("GetInterface", |out| unsafe {
            (access.v().interface)(access.0, &texture_id, out)
        })?;
        let context = &self.context;
        let mut mapped = Mapped::default();
        unsafe {
            (context.v().copy_resource)(context.0, self.staging.0, texture.0);
            check(
                (context.v().map)(context.0, self.staging.0, 0, 1, 0, &mut mapped),
                "Map",
            )?;
            let width = (self.size.width as usize & !1) * 4;
            for (y, row) in pixels.chunks_exact_mut(width).enumerate() {
                row.as_mut_ptr()
                    .copy_from_nonoverlapping(mapped.data.add(y * mapped.pitch as usize), width);
            }
            (context.v().unmap)(context.0, self.staging.0, 0);
        }
        close(&frame);
        Ok(true)
    }
}

// Virtual displays without a working WGC/D3D device use a persistent
// top-down DIB. No window display-affinity flags are changed.
struct Gdi {
    screen: HDC,
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: Raw,
}

impl Gdi {
    fn new(area: Rect) -> Result<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: area.width as i32,
                biHeight: -(area.height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let mut dib = Self {
                screen: GetDC(null_mut()),
                dc: null_mut(),
                bitmap: null_mut(),
                old: null_mut(),
                bits: null_mut(),
            };
            if dib.screen.is_null() {
                return Err(unavailable(io::Error::last_os_error()));
            }
            dib.dc = CreateCompatibleDC(dib.screen);
            dib.bitmap = CreateDIBSection(
                dib.screen,
                &info,
                DIB_RGB_COLORS,
                &mut dib.bits,
                null_mut(),
                0,
            );
            if dib.dc.is_null() || dib.bitmap.is_null() || dib.bits.is_null() {
                return Err(unavailable(io::Error::last_os_error()));
            }
            dib.old = SelectObject(dib.dc, dib.bitmap);
            if dib.old.is_null() {
                return Err(unavailable(io::Error::last_os_error()));
            }
            Ok(dib)
        }
    }

    fn read(&self, area: Rect, pixels: &mut [u8], include_hud: bool) -> Result<()> {
        let _guard = reserve_frame(include_hud)?;
        unsafe {
            if BitBlt(
                self.dc,
                0,
                0,
                area.width as i32,
                area.height as i32,
                self.screen,
                area.x,
                area.y,
                SRCCOPY | CAPTUREBLT,
            ) == 0
                || GdiFlush() == 0
            {
                return Err(unavailable(io::Error::last_os_error()));
            }
            pixels
                .as_mut_ptr()
                .copy_from_nonoverlapping(self.bits.cast(), pixels.len());
        }
        Ok(())
    }
}

impl Drop for Gdi {
    fn drop(&mut self) {
        unsafe {
            if !self.old.is_null() {
                SelectObject(self.dc, self.old);
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
            if !self.dc.is_null() {
                DeleteDC(self.dc);
            }
            if !self.screen.is_null() {
                ReleaseDC(null_mut(), self.screen);
            }
        }
    }
}

// Never keep the shared desktop-observation mutex across polling sleeps or encoding.
fn reserve_frame(include_hud: bool) -> Result<Option<win32::CaptureGuard>> {
    (!include_hud)
        .then(win32::reserve_clean_capture)
        .transpose()
        .map_err(|e| RecordingError::new(Code::CleanUnsupported, e.to_string()))
}

enum Capture {
    Wgc(Wgc),
    Gdi(Gdi),
}

impl Capture {
    fn start(monitor: Rect, area: Rect, pixels: &mut [u8], include_hud: bool) -> Result<Self> {
        match Wgc::start(monitor, pixels, include_hud) {
            Ok(capture) => Ok(Self::Wgc(capture)),
            Err(e) if matches!(e.code, Code::PermissionDenied | Code::CleanUnsupported) => Err(e),
            Err(e) => {
                tracing::info!(kind = ?e.code, "wgc_fallback_gdi");
                let gdi = Gdi::new(area)?;
                gdi.read(area, pixels, include_hud)?;
                Ok(Self::Gdi(gdi))
            }
        }
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

#[derive(Default)]
pub struct WinRecorder;

struct Session {
    stop: mpsc::Sender<()>,
    worker: thread::JoinHandle<Result<RecordingOutcome>>,
}

impl ActiveRecordingSession for Session {
    fn stop(self: Box<Self>) -> Result<RecordingOutcome> {
        let _ = self.stop.send(());
        self.worker
            .join()
            .map_err(|_| unavailable("Windows recording thread stopped"))?
    }
}

impl RecordingBackend for WinRecorder {
    fn probe(&self, settings: &RecordingSettings) -> Result<String> {
        hud_snapshot::for_recording(settings.include_hud)?;
        Library::load(w!("mfplat.dll"))?;
        Library::load(w!("mfreadwrite.dll"))?;
        Ok("Media Foundation H.264".into())
    }

    fn start(
        &self,
        req: RecordingStartRequest,
        temp_path: PathBuf,
        tap: Option<Arc<AudioTap>>,
        status: watch::Sender<RecordingStatus>,
    ) -> Result<Box<dyn ActiveRecordingSession>> {
        hud_snapshot::for_recording(req.settings.include_hud)?;
        let (stop, rx) = mpsc::channel();
        let (ready, started) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("recording-win".into())
            .spawn(move || {
                let _recording = hud_snapshot::begin_recording(req.settings.include_hud);
                let result = record(req, temp_path, tap, &status, rx, ready);
                if let Err(err) = &result {
                    status.send_modify(|s| {
                        s.error_code = Some(err.code);
                        s.error_detail = Some(err.detail.clone());
                    });
                }
                result
            })
            .map_err(unavailable)?;
        let session = Box::new(Session { stop, worker });
        if started.recv().is_err() {
            session.stop()?;
            return Err(unavailable("Windows recording did not start"));
        }
        Ok(session)
    }
}

fn record(
    req: RecordingStartRequest,
    file: PathBuf,
    tap: Option<Arc<AudioTap>>,
    status: &watch::Sender<RecordingStatus>,
    stop: mpsc::Receiver<()>,
    ready: mpsc::Sender<()>,
) -> Result<RecordingOutcome> {
    check(
        unsafe { CoInitializeEx(null(), COINIT_MULTITHREADED as u32) },
        "CoInitializeEx",
    )?;
    let _com = Apartment;
    let _physical = win32::gdi::PhysicalPixels::enter().map_err(unavailable)?;
    let mf = Mf::load()?;
    let monitor = win32::enumerate_monitors()
        .map_err(unavailable)?
        .into_iter()
        .find(|m| req.monitor_id.as_ref().map_or(m.primary, |id| id == &m.id))
        .ok_or_else(|| unavailable("Recording monitor is unavailable"))?
        .bounds;
    // H.264 requires even dimensions. Trim at most the final row/column.
    let area = Rect {
        width: monitor.width & !1,
        height: monitor.height & !1,
        ..monitor
    };
    let len = area
        .width
        .checked_mul(area.height)
        .and_then(|n| n.checked_mul(4))
        .filter(|n| *n != 0)
        .ok_or_else(|| unavailable("Invalid monitor dimensions"))?;
    let mut pixels = vec![0; len as usize];
    let path = std::path::absolute(&file).map_err(unavailable)?;
    if path.try_exists().map_err(unavailable)? {
        return Err(RecordingError::new(
            Code::IoError,
            "Recording destination already exists",
        ));
    }
    let include_hud = req.settings.include_hud;
    let capture = Capture::start(monitor, area, &mut pixels, include_hud)?;
    let source = match capture {
        Capture::Wgc(_) => "Windows Graphics Capture",
        Capture::Gdi(_) => "GDI BitBlt fallback",
    };
    let (video, mode) = match Sink::video(&mf, &path, area, true) {
        Ok(sink) => {
            let mode = sink
                .writer
                .acceleration(sink.stream)
                .unwrap_or("acceleration unconfirmed");
            (sink, mode)
        }
        Err(e) if e.code == Code::EncoderFailed => {
            tracing::info!(kind = ?e.code, "encoder_fallback_software");
            (Sink::video(&mf, &path, area, false)?, "software fallback")
        }
        Err(e) => return Err(e),
    };
    let encoder = format!("{source} / Media Foundation H.264 ({mode})");
    let origin = timestamp_ns();
    let mut mixer = tap.as_deref().map(|t| AudioMixer::subscribe(t, origin));
    let start = Instant::now();
    let mut sound: Option<Sound> = None;
    let id = uuid::Uuid::new_v4();
    let audio = path.with_extension(format!("{id}.audio.mp4"));
    let movie = path.with_extension(format!("{id}.mux.mp4"));
    let mut first = true;
    let mut stopping = false;
    let period = Duration::from_secs(1) / FPS;
    let result = (|| -> Result<()> {
        loop {
            if !stopping {
                let pts = if first {
                    0
                } else {
                    (start.elapsed().as_nanos() / 100) as i64
                };
                if !first {
                    match &capture {
                        Capture::Wgc(c) => {
                            c.read(&mut pixels, include_hud)?;
                        }
                        Capture::Gdi(c) => c.read(area, &mut pixels, include_hud)?,
                    }
                }
                let snapshot = hud_snapshot::for_recording(include_hud)?;
                let hud = snapshot.as_deref().map(|hud| (area, hud));
                video.writer.write(
                    video.stream,
                    &mf.packet(&pixels, pts, SECOND / i64::from(FPS), hud)?,
                )?;
                if first {
                    first = false;
                    status.send_modify(|s| {
                        s.state = State::Recording;
                        s.encoder = Some(encoder.clone());
                        s.has_audio = false;
                        s.error_code = None;
                        s.error_detail = None;
                    });
                    let _ = ready.send(());
                }
            }
            if let Some(mixer) = &mut mixer {
                let now = timestamp_ns();
                let end = if stopping {
                    now
                } else {
                    now.saturating_sub(50_000_000)
                };
                let mut result = Ok(());
                mixer.drain(end, false, |index, pcm| {
                    if result.is_err() {
                        return;
                    }
                    if let Some(track) = &sound {
                        result = track.write(&mf, index, pcm);
                    } else {
                        result = Sound::start(&mf, &audio, index).and_then(|track| {
                            track.write(&mf, index, pcm)?;
                            sound = Some(track);
                            status.send_modify(|s| s.has_audio = true);
                            Ok(())
                        });
                    }
                });
                result?;
            }
            if stopping {
                return Ok(());
            }
            let elapsed = start.elapsed();
            let wait =
                period - Duration::from_nanos((elapsed.as_nanos() % period.as_nanos()) as u64);
            stopping = !matches!(
                stop.recv_timeout(wait),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) || status.borrow().state == State::Stopping;
        }
    })();
    drop(capture);
    let elapsed_secs = start.elapsed().as_secs();
    // A clean-capture failure after the ready signal leaves a usable prefix.
    // A failed Finalize must still prevent publication of the fragment.
    let result = video.writer.finish().and(result);
    let keep = result.is_ok()
        || (!first
            && !include_hud
            && result
                .as_ref()
                .is_err_and(|e| e.code == Code::CleanUnsupported));
    let has_audio = if let (true, Some(track)) = (keep, sound) {
        track
            .mux(&mf, &path, &audio, &movie)
            .inspect_err(|error| {
                tracing::warn!(kind = ?error.code, "audio_mux_failed");
                status.send_modify(|s| s.has_audio = false);
            })
            .is_ok()
    } else {
        false
    };
    let _ = fs::remove_file(audio);
    let _ = fs::remove_file(movie);
    result?;
    Ok(RecordingOutcome {
        file,
        elapsed_secs,
        has_audio,
        encoder,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_skia::Pixmap;

    #[test]
    fn hud_clips_premultiplied_layers_at_negative_monitor_origin() {
        let area = Rect {
            x: -2,
            y: 10,
            width: 3,
            height: 2,
        };
        let workspace = Rect {
            x: -3,
            y: 9,
            width: 6,
            height: 3,
        };
        let mut canvas = Pixmap::new(6, 3).unwrap();
        canvas.data_mut()[28..32].copy_from_slice(&[128, 0, 0, 128]);
        let mut pill = Pixmap::new(2, 1).unwrap();
        pill.data_mut()
            .copy_from_slice(&[0, 255, 0, 255, 0, 0, 255, 255]);
        let mut panel = Pixmap::new(1, 1).unwrap();
        panel.data_mut().copy_from_slice(&[0, 0, 128, 128]);
        let hud = HudSnapshot {
            workspace,
            canvas: Some((workspace, canvas)),
            pill: Some((
                Rect {
                    x: 0,
                    y: 11,
                    width: 2,
                    height: 1,
                },
                pill,
            )),
            panel: Some((
                Rect {
                    x: 0,
                    y: 11,
                    width: 1,
                    height: 1,
                },
                panel,
            )),
        };
        let mut frame = [100, 80, 60, 255].repeat(6);
        hud_snapshot::composite(&mut frame, area, &hud);
        let pixels = frame.as_chunks::<4>().0;
        assert_eq!(pixels[0], [50, 40, 158, 255]);
        assert_eq!(pixels[1..5], [[100, 80, 60, 255]; 4]);
        assert_eq!(pixels[5], [128, 127, 0, 255]);
    }
}
