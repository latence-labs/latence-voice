//! Native pure-Rust Windows COM SFX Audio Processing Object (`latence_voice_apo.dll`).
//!
//! Runs directly inside Windows' `audiodg.exe` capture graph — ZERO Equalizer APO required,
//! ZERO background processes, ZERO virtual audio cables, ZERO GPU/VRAM, and 1-nanosecond
//! lock-free live parameter hot-reload (switch instantly between `AI 10 ms` and `Zero-Latency 0 ms`).

#![allow(non_snake_case, non_camel_case_types)]

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{fence, AtomicU32, Ordering};
use latence_voice_dsp::{
    LiveParams, ProcessingMode, VoiceProcessor, LIVE_PARAMS_MAGIC, LIVE_PARAMS_PATH,
};
use windows::core::{implement, IUnknown, IUnknown_Vtbl, Interface, BOOL, GUID, HRESULT, PCWSTR};
use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, CloseHandle, E_INVALIDARG, E_NOINTERFACE,
    E_OUTOFMEMORY, E_POINTER, HANDLE, INVALID_HANDLE_VALUE, S_FALSE, S_OK,
};
use windows::Win32::Media::Audio::Apo::{
    APO_CONNECTION_DESCRIPTOR, APO_CONNECTION_PROPERTY, APO_FLAG,
    APO_FLAG_BITSPERSAMPLE_MUST_MATCH, APO_FLAG_FRAMESPERSECOND_MUST_MATCH, APO_FLAG_INPLACE,
    APO_FLAG_SAMPLESPERFRAME_MUST_MATCH, APO_REG_PROPERTIES, AUDIOMEDIATYPE_EQUAL_FORMAT_DATA,
    AUDIOMEDIATYPE_EQUAL_FORMAT_TYPES, BUFFER_SILENT, BUFFER_VALID, IAudioMediaType,
    IAudioMediaType_Impl, IAudioProcessingObject, IAudioProcessingObjectConfiguration,
    IAudioProcessingObjectConfiguration_Vtbl, IAudioProcessingObjectRT,
    IAudioProcessingObjectRT_Vtbl, IAudioProcessingObject_Vtbl, IAudioSystemEffects,
    IAudioSystemEffects2, IAudioSystemEffects2_Vtbl, IAudioSystemEffects_Vtbl,
    UNCOMPRESSEDAUDIOFORMAT,
};
use windows::Win32::Media::Audio::{WAVEFORMATEX, WAVEFORMATEXTENSIBLE};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::System::Com::{CoTaskMemAlloc, IClassFactory, IClassFactory_Impl};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS,
    PAGE_READONLY,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};

/// Unique COM CLSID for Latence Voice Native Capture SFX APO:
/// `{7A41E9C0-4C4E-4B1B-9F2A-8E5D1A70C301}`
pub const CLSID_LATENCE_VOICE_APO: GUID = GUID::from_u128(0x7a41e9c0_4c4e_4b1b_9f2a_8e5d1a70c301);

/// Standard Windows `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` GUID.
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

/// `APOERR_FORMAT_NOT_SUPPORTED` (`0x887D0007`) & `APOERR_ALREADY_UNLOCKED` (`0x887D0003`).
const APOERR_FORMAT_NOT_SUPPORTED: HRESULT = HRESULT(0x887D_0007u32 as i32);
const APOERR_NOT_LOCKED: HRESULT = HRESULT(0x887D_0003u32 as i32);

/// Combined APO flags: In-Place + SamplesPerFrame + FramesPerSecond + BitsPerSample must match (`15`).
pub const LATENCE_APO_FLAGS: i32 = APO_FLAG_INPLACE.0
    | APO_FLAG_SAMPLESPERFRAME_MUST_MATCH.0
    | APO_FLAG_FRAMESPERSECOND_MUST_MATCH.0
    | APO_FLAG_BITSPERSAMPLE_MUST_MATCH.0;

static LIVE_OBJECTS: AtomicU32 = AtomicU32::new(0);
static SERVER_LOCKS: AtomicU32 = AtomicU32::new(0);

// ---------------------------------------------------------------------------
// Pure-Rust IAudioMediaType (zero undocumented AudioEng.dll dependency!)
// ---------------------------------------------------------------------------

#[implement(IAudioMediaType)]
struct FloatAudioMediaType {
    wfx: WAVEFORMATEXTENSIBLE,
    uncompressed: UNCOMPRESSEDAUDIOFORMAT,
}

impl FloatAudioMediaType {
    fn new(channels: u32, sample_rate: f32, channel_mask: u32) -> IAudioMediaType {
        let ch = channels.clamp(1, 8) as u16;
        let sr = sample_rate.round() as u32;
        let mask = if channel_mask != 0 {
            channel_mask
        } else if ch == 1 {
            0x4 // SPEAKER_FRONT_CENTER
        } else if ch == 2 {
            0x3 // SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT
        } else {
            (1u32 << ch) - 1
        };

        let mut wfx: WAVEFORMATEXTENSIBLE = unsafe { core::mem::zeroed() };
        wfx.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE as u16;
        wfx.Format.nChannels = ch;
        wfx.Format.nSamplesPerSec = sr;
        wfx.Format.wBitsPerSample = 32;
        wfx.Format.nBlockAlign = ch * 4;
        wfx.Format.nAvgBytesPerSec = sr * (ch as u32 * 4);
        wfx.Format.cbSize = 22;
        wfx.Samples.wValidBitsPerSample = 32;
        wfx.dwChannelMask = mask;
        wfx.SubFormat = KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;

        let uncompressed = UNCOMPRESSEDAUDIOFORMAT {
            guidFormatType: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
            dwSamplesPerFrame: ch as u32,
            dwBytesPerSampleContainer: 4,
            dwValidBitsPerSample: 32,
            fFramesPerSecond: sample_rate,
            dwChannelMask: mask,
        };

        Self { wfx, uncompressed }.into()
    }
}

impl IAudioMediaType_Impl for FloatAudioMediaType_Impl {
    fn IsCompressedFormat(&self) -> windows::core::Result<BOOL> {
        Ok(BOOL(0))
    }

    fn IsEqual(&self, other: windows::core::Ref<'_, IAudioMediaType>) -> windows::core::Result<u32> {
        let Some(other_mt) = other.as_ref() else {
            return Err(E_POINTER.into());
        };
        let mut o = UNCOMPRESSEDAUDIOFORMAT::default();
        if unsafe { other_mt.GetUncompressedAudioFormat(&mut o) }.is_err() {
            return Ok(0);
        }
        let s = &self.uncompressed;
        if o.guidFormatType != s.guidFormatType {
            return Ok(0);
        }
        if o.dwSamplesPerFrame == s.dwSamplesPerFrame
            && o.dwBytesPerSampleContainer == s.dwBytesPerSampleContainer
            && o.dwValidBitsPerSample == s.dwValidBitsPerSample
            && (o.fFramesPerSecond - s.fFramesPerSecond).abs() < 0.5
        {
            Ok(AUDIOMEDIATYPE_EQUAL_FORMAT_TYPES | AUDIOMEDIATYPE_EQUAL_FORMAT_DATA)
        } else {
            Ok(AUDIOMEDIATYPE_EQUAL_FORMAT_TYPES)
        }
    }

    fn GetAudioFormat(&self) -> *mut WAVEFORMATEX {
        &self.wfx.Format as *const WAVEFORMATEX as *mut WAVEFORMATEX
    }

    fn GetUncompressedAudioFormat(
        &self,
        dst: *mut UNCOMPRESSEDAUDIOFORMAT,
    ) -> windows::core::Result<()> {
        if dst.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *dst = self.uncompressed };
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Lock-free cross-session shared memory mapping for live parameter hot-reload
// ---------------------------------------------------------------------------

struct MappedParams {
    file: HANDLE,
    mapping: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

impl MappedParams {
    unsafe fn open(path: &str) -> Option<Self> {
        let wide: Vec<u16> = path.encode_utf16().chain(core::iter::once(0)).collect();
        let file = CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .ok()?;
        if file == INVALID_HANDLE_VALUE || file.is_invalid() {
            return None;
        }
        let mapping = CreateFileMappingW(file, None, PAGE_READONLY, 0, 64, PCWSTR::null()).ok();
        let Some(mapping) = mapping else {
            let _ = CloseHandle(file);
            return None;
        };
        let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 64);
        if view.Value.is_null() {
            let _ = CloseHandle(mapping);
            let _ = CloseHandle(file);
            return None;
        }
        Some(Self {
            file,
            mapping,
            view,
        })
    }

    /// Lock-free read of `LiveParams` using a 2-read sequence check (zero syscalls!).
    #[inline(always)]
    unsafe fn poll_if_changed(&self, last_seq: &mut u32) -> Option<LiveParams> {
        let base = self.view.Value as *const u32;
        let seq1 = (&*base.add(1) as *const u32 as *const AtomicU32).read_volatile();
        // Actually use an AtomicU32 reference directly so Acquire ordering is enforced:
        let _ = seq1;
        let seq_atom = &*(base.add(1) as *const AtomicU32);
        let s1 = seq_atom.load(Ordering::Acquire);
        if s1 == *last_seq || (s1 & 1) == 1 {
            return None; // unchanged or writer mid-update (odd seq)
        }
        let lp = ptr::read_volatile(base as *const LiveParams);
        fence(Ordering::Acquire);
        let s2 = seq_atom.load(Ordering::Acquire);
        if s1 == s2 && lp.magic == LIVE_PARAMS_MAGIC {
            *last_seq = s1;
            Some(lp)
        } else {
            None
        }
    }
}

impl Drop for MappedParams {
    fn drop(&mut self) {
        unsafe {
            if !self.view.Value.is_null() {
                let _ = UnmapViewOfFile(self.view);
            }
            if !self.mapping.is_invalid() {
                let _ = CloseHandle(self.mapping);
            }
            if !self.file.is_invalid() {
                let _ = CloseHandle(self.file);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Internal APO processing state
// ---------------------------------------------------------------------------

struct ApoState {
    locked: bool,
    channels: usize,
    sample_rate: f32,
    processors: Vec<VoiceProcessor>,
    scratch: Vec<f32>,
    mapped_params: Option<MappedParams>,
    last_seq: u32,
    current_mode: ProcessingMode,
    params_path: String,
}

impl ApoState {
    fn new(params_path: String) -> Self {
        let mut s = Self {
            locked: false,
            channels: 1,
            sample_rate: 48_000.0,
            processors: Vec::new(),
            scratch: Vec::new(),
            mapped_params: None,
            last_seq: 0,
            current_mode: ProcessingMode::Ai10ms,
            params_path,
        };
        s.try_open_params();
        s
    }

    fn try_open_params(&mut self) {
        if self.mapped_params.is_none() {
            self.mapped_params = unsafe { MappedParams::open(&self.params_path) };
            self.last_seq = 0;
        }
    }

    #[inline(always)]
    unsafe fn sync_live_params(&mut self) {
        if let Some(ref mp) = self.mapped_params {
            if let Some(lp) = mp.poll_if_changed(&mut self.last_seq) {
                self.current_mode = ProcessingMode::from_u32(lp.mode);
                for p in &mut self.processors {
                    p.apply_live_params(&lp);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Manual multi-interface COM object with FULL COM Aggregation support!
// (Windows audiodg.exe ALWAYS aggregates SFX APOs with pUnkOuter != NULL.)
// ---------------------------------------------------------------------------

#[repr(C)]
struct LatenceVoiceApo {
    vtbl_apo: *const IAudioProcessingObject_Vtbl,              // offset 0 (delegating)
    vtbl_cfg: *const IAudioProcessingObjectConfiguration_Vtbl, // offset 1 (delegating)
    vtbl_rt: *const IAudioProcessingObjectRT_Vtbl,             // offset 2 (delegating)
    vtbl_fx: *const IAudioSystemEffects2_Vtbl,                 // offset 3 (delegating)
    vtbl_nd_unk: *const IUnknown_Vtbl,                         // offset 4 (non-delegating IUnknown)
    outer: *mut c_void,                                        // controlling outer IUnknown (unowned) or null
    ref_count: AtomicU32,
    state: UnsafeCell<ApoState>,
}

impl LatenceVoiceApo {
    fn create_with_path(params_path: String, outer: *mut c_void) -> *mut LatenceVoiceApo {
        LIVE_OBJECTS.fetch_add(1, Ordering::Relaxed);
        Box::into_raw(Box::new(Self {
            vtbl_apo: &VTBL_APO,
            vtbl_cfg: &VTBL_CFG,
            vtbl_rt: &VTBL_RT,
            vtbl_fx: &VTBL_FX2,
            vtbl_nd_unk: &VTBL_ND_UNK,
            outer,
            ref_count: AtomicU32::new(1),
            state: UnsafeCell::new(ApoState::new(params_path)),
        }))
    }

    #[inline(always)]
    unsafe fn from_iface<const OFFSET: isize>(this: *mut c_void) -> *mut LatenceVoiceApo {
        (this as *mut usize).offset(-OFFSET) as *mut LatenceVoiceApo
    }

    /// Non-delegating QueryInterface: exposes inner interfaces directly (used by outer aggregator
    /// and by non-aggregated callers).
    unsafe fn non_delegating_qi(&mut self, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
        if ppv.is_null() {
            return E_POINTER;
        }
        *ppv = ptr::null_mut();
        if riid.is_null() {
            return E_POINTER;
        }
        let iid = *riid;
        let is_iunknown = iid == IUnknown::IID;
        let ptr_out: *mut c_void = if is_iunknown {
            if !self.outer.is_null() {
                &mut self.vtbl_nd_unk as *mut _ as *mut c_void
            } else {
                &mut self.vtbl_apo as *mut _ as *mut c_void
            }
        } else if iid == IAudioProcessingObject::IID {
            &mut self.vtbl_apo as *mut _ as *mut c_void
        } else if iid == IAudioProcessingObjectConfiguration::IID {
            &mut self.vtbl_cfg as *mut _ as *mut c_void
        } else if iid == IAudioProcessingObjectRT::IID {
            &mut self.vtbl_rt as *mut _ as *mut c_void
        } else if iid == IAudioSystemEffects::IID || iid == IAudioSystemEffects2::IID {
            &mut self.vtbl_fx as *mut _ as *mut c_void
        } else {
            return E_NOINTERFACE;
        };
        // COM Aggregation rule: delegating interface pointers (all non-IUnknown interfaces when
        // aggregated) forward Release() to `outer`, so QI MUST AddRef() `outer`, NOT `self`!
        if !is_iunknown && !self.outer.is_null() {
            let vtbl = *(self.outer as *const *const IUnknown_Vtbl);
            ((*vtbl).AddRef)(self.outer);
        } else {
            self.add_ref();
        }
        *ppv = ptr_out;
        S_OK
    }

    #[inline(always)]
    fn add_ref(&self) -> u32 {
        self.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe fn release(this: *mut LatenceVoiceApo) -> u32 {
        let prev = (*this).ref_count.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            fence(Ordering::Acquire);
            drop(Box::from_raw(this));
            LIVE_OBJECTS.fetch_sub(1, Ordering::Relaxed);
            0
        } else {
            prev - 1
        }
    }
}

/// Delegating IUnknown thunks (offsets 0..=3): forward to `outer` when aggregated!
unsafe extern "system" fn qi_thunk<const OFFSET: isize>(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    let obj = LatenceVoiceApo::from_iface::<OFFSET>(this);
    let outer = (*obj).outer;
    if !outer.is_null() {
        let vtbl = *(outer as *const *const IUnknown_Vtbl);
        ((*vtbl).QueryInterface)(outer, riid, ppv)
    } else {
        (*obj).non_delegating_qi(riid, ppv)
    }
}

unsafe extern "system" fn addref_thunk<const OFFSET: isize>(this: *mut c_void) -> u32 {
    let obj = LatenceVoiceApo::from_iface::<OFFSET>(this);
    let outer = (*obj).outer;
    if !outer.is_null() {
        let vtbl = *(outer as *const *const IUnknown_Vtbl);
        ((*vtbl).AddRef)(outer)
    } else {
        (*obj).add_ref()
    }
}

unsafe extern "system" fn release_thunk<const OFFSET: isize>(this: *mut c_void) -> u32 {
    let obj = LatenceVoiceApo::from_iface::<OFFSET>(this);
    let outer = (*obj).outer;
    if !outer.is_null() {
        let vtbl = *(outer as *const *const IUnknown_Vtbl);
        ((*vtbl).Release)(outer)
    } else {
        LatenceVoiceApo::release(obj)
    }
}

/// Non-delegating IUnknown thunks (offset 4): always operate directly on the inner APO object!
unsafe extern "system" fn nd_qi_thunk(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    let obj = LatenceVoiceApo::from_iface::<4>(this);
    (*obj).non_delegating_qi(riid, ppv)
}

unsafe extern "system" fn nd_addref_thunk(this: *mut c_void) -> u32 {
    let obj = LatenceVoiceApo::from_iface::<4>(this);
    (*obj).add_ref()
}

unsafe extern "system" fn nd_release_thunk(this: *mut c_void) -> u32 {
    let obj = LatenceVoiceApo::from_iface::<4>(this);
    LatenceVoiceApo::release(obj)
}

// --- IAudioProcessingObject methods (offset 0) ---

unsafe extern "system" fn apo_reset(this: *mut c_void) -> HRESULT {
    let obj = LatenceVoiceApo::from_iface::<0>(this);
    let st = &mut *(*obj).state.get();
    for p in &mut st.processors {
        p.reset();
    }
    S_OK
}

unsafe extern "system" fn apo_get_latency(this: *mut c_void, ptime: *mut i64) -> HRESULT {
    if ptime.is_null() {
        return E_POINTER;
    }
    let obj = LatenceVoiceApo::from_iface::<0>(this);
    let st = &mut *(*obj).state.get();
    st.try_open_params();
    st.sync_live_params();
    // 100-ns HNSTIME units: 100_000 = 10.00 ms (AI RNNoise STFT hop); 0 = 0.00 ms (Zero-Latency / Bypass)
    *ptime = match st.current_mode {
        ProcessingMode::Ai10ms => 100_000,
        ProcessingMode::ZeroLatency0ms | ProcessingMode::Bypass => 0,
    };
    S_OK
}

fn write_utf16_fixed(dst: &mut [u16; 256], text: &str) {
    dst.fill(0);
    for (i, u) in text.encode_utf16().take(255).enumerate() {
        dst[i] = u;
    }
}

unsafe extern "system" fn apo_get_reg_props(
    _this: *mut c_void,
    ppregprops: *mut *mut APO_REG_PROPERTIES,
) -> HRESULT {
    if ppregprops.is_null() {
        return E_POINTER;
    }
    let sz = core::mem::size_of::<APO_REG_PROPERTIES>();
    let mem = CoTaskMemAlloc(sz) as *mut APO_REG_PROPERTIES;
    if mem.is_null() {
        *ppregprops = ptr::null_mut();
        return E_OUTOFMEMORY;
    }
    ptr::write_bytes(mem, 0, 1);
    let props = &mut *mem;
    props.clsid = CLSID_LATENCE_VOICE_APO;
    props.Flags = APO_FLAG(LATENCE_APO_FLAGS);
    write_utf16_fixed(&mut props.szFriendlyName, "Latence Voice Native APO");
    write_utf16_fixed(&mut props.szCopyrightInfo, "Copyright (c) 2026 Latence Labs");
    props.u32MajorVersion = 2;
    props.u32MinorVersion = 0;
    props.u32MinInputConnections = 1;
    props.u32MaxInputConnections = 1;
    props.u32MinOutputConnections = 1;
    props.u32MaxOutputConnections = 1;
    props.u32MaxInstances = u32::MAX;
    props.u32NumAPOInterfaces = 1;
    props.iidAPOInterfaceList = [IAudioProcessingObject::IID];
    *ppregprops = mem;
    S_OK
}

unsafe extern "system" fn apo_initialize(
    this: *mut c_void,
    _cbdatasize: u32,
    _pbydata: *const u8,
) -> HRESULT {
    let obj = LatenceVoiceApo::from_iface::<0>(this);
    let st = &mut *(*obj).state.get();
    st.try_open_params();
    S_OK
}

unsafe fn check_format_supported(
    opposite: *mut c_void,
    requested: *mut c_void,
    supported_out: *mut *mut c_void,
) -> HRESULT {
    if requested.is_null() || supported_out.is_null() {
        return E_POINTER;
    }
    *supported_out = ptr::null_mut();

    // Borrow COM interfaces without taking ownership of the caller's refcount
    let req_ref: &IAudioMediaType = &*(&requested as *const *mut c_void as *const IAudioMediaType);
    let mut u_req = UNCOMPRESSEDAUDIOFORMAT::default();
    if req_ref.GetUncompressedAudioFormat(&mut u_req).is_err() {
        return APOERR_FORMAT_NOT_SUPPORTED;
    }

    let (target_ch, target_rate, target_mask) = if !opposite.is_null() {
        let opp_ref: &IAudioMediaType =
            &*(&opposite as *const *mut c_void as *const IAudioMediaType);
        let mut u_opp = UNCOMPRESSEDAUDIOFORMAT::default();
        if opp_ref.GetUncompressedAudioFormat(&mut u_opp).is_err() {
            return APOERR_FORMAT_NOT_SUPPORTED;
        }
        (
            u_opp.dwSamplesPerFrame,
            u_opp.fFramesPerSecond,
            u_opp.dwChannelMask,
        )
    } else {
        (
            u_req.dwSamplesPerFrame,
            u_req.fFramesPerSecond,
            u_req.dwChannelMask,
        )
    };

    if target_ch == 0 || target_ch > 8 || target_rate < 8000.0 || target_rate > 192_000.0 {
        return APOERR_FORMAT_NOT_SUPPORTED;
    }

    let is_float32 = u_req.guidFormatType == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        && u_req.dwBytesPerSampleContainer == 4
        && u_req.dwValidBitsPerSample == 32;
    let matches_target = u_req.dwSamplesPerFrame == target_ch
        && (u_req.fFramesPerSecond - target_rate).abs() < 1.0;

    if is_float32 && matches_target {
        let cloned: IAudioMediaType = req_ref.clone();
        *supported_out = cloned.into_raw();
        S_OK
    } else {
        // Suggest 32-bit IEEE float with matching channels & sample rate so AudioEng inserts
        // its lossless PCM24/PCM16 -> Float32 converter automatically!
        let suggested = FloatAudioMediaType::new(target_ch, target_rate, target_mask);
        *supported_out = suggested.into_raw();
        S_FALSE
    }
}

unsafe extern "system" fn apo_is_input_supported(
    _this: *mut c_void,
    opposite: *mut c_void,
    requested: *mut c_void,
    supported_out: *mut *mut c_void,
) -> HRESULT {
    check_format_supported(opposite, requested, supported_out)
}

unsafe extern "system" fn apo_is_output_supported(
    _this: *mut c_void,
    opposite: *mut c_void,
    requested: *mut c_void,
    supported_out: *mut *mut c_void,
) -> HRESULT {
    check_format_supported(opposite, requested, supported_out)
}

unsafe extern "system" fn apo_get_input_channel_count(
    this: *mut c_void,
    out_ch: *mut u32,
) -> HRESULT {
    if out_ch.is_null() {
        return E_POINTER;
    }
    let obj = LatenceVoiceApo::from_iface::<0>(this);
    let st = &*(*obj).state.get();
    *out_ch = st.channels as u32;
    S_OK
}

// --- IAudioProcessingObjectConfiguration methods (offset 1) ---

unsafe extern "system" fn cfg_lock_for_process(
    this: *mut c_void,
    num_in: u32,
    pp_in: *const *const APO_CONNECTION_DESCRIPTOR,
    num_out: u32,
    pp_out: *const *const APO_CONNECTION_DESCRIPTOR,
) -> HRESULT {
    if num_in != 1 || num_out != 1 || pp_in.is_null() || pp_out.is_null() {
        return E_INVALIDARG;
    }
    let in_desc = *pp_in;
    let out_desc = *pp_out;
    if in_desc.is_null() || out_desc.is_null() {
        return E_POINTER;
    }

    let mut fmt = UNCOMPRESSEDAUDIOFORMAT::default();
    if let Some(ref mt) = *(*in_desc).pFormat {
        if mt.GetUncompressedAudioFormat(&mut fmt).is_err() {
            return APOERR_FORMAT_NOT_SUPPORTED;
        }
    } else {
        return APOERR_FORMAT_NOT_SUPPORTED;
    }

    let ch = (fmt.dwSamplesPerFrame as usize).clamp(1, 8);
    let sr = if fmt.fFramesPerSecond > 0.0 {
        fmt.fFramesPerSecond
    } else {
        48_000.0
    };
    let max_frames = ((*in_desc).u32MaxFrameCount as usize).max(4096);

    let obj = LatenceVoiceApo::from_iface::<1>(this);
    let st = &mut *(*obj).state.get();
    st.channels = ch;
    st.sample_rate = sr;
    st.processors.clear();
    st.processors.reserve_exact(ch);
    for _ in 0..ch {
        let mut p = VoiceProcessor::new();
        p.set_sample_rate(sr);
        st.processors.push(p);
    }
    if ch > 1 {
        st.scratch.resize(max_frames, 0.0);
    } else {
        st.scratch.clear();
    }

    st.try_open_params();
    st.last_seq = 0; // force initial sync on lock
    st.sync_live_params();
    st.locked = true;
    S_OK
}

unsafe extern "system" fn cfg_unlock_for_process(this: *mut c_void) -> HRESULT {
    let obj = LatenceVoiceApo::from_iface::<1>(this);
    let st = &mut *(*obj).state.get();
    if !st.locked {
        return APOERR_NOT_LOCKED;
    }
    st.locked = false;
    S_OK
}

// --- IAudioProcessingObjectRT methods (offset 2) — REAL-TIME AUDIO THREAD! ---

unsafe extern "system" fn rt_apo_process(
    this: *mut c_void,
    num_in: u32,
    pp_in: *const *const APO_CONNECTION_PROPERTY,
    num_out: u32,
    pp_out: *mut *mut APO_CONNECTION_PROPERTY,
) {
    if num_in == 0 || num_out == 0 || pp_in.is_null() || pp_out.is_null() {
        return;
    }
    let in_prop = *pp_in;
    let out_prop = *pp_out;
    if in_prop.is_null() || out_prop.is_null() {
        return;
    }

    let valid_frames = (*in_prop).u32ValidFrameCount as usize;
    (*out_prop).u32ValidFrameCount = (*in_prop).u32ValidFrameCount;

    if valid_frames == 0 || (*in_prop).u32BufferFlags == BUFFER_SILENT {
        (*out_prop).u32BufferFlags = BUFFER_SILENT;
        return;
    }
    (*out_prop).u32BufferFlags = BUFFER_VALID;

    let in_ptr = (*in_prop).pBuffer as *const f32;
    let out_ptr = (*out_prop).pBuffer as *mut f32;
    if in_ptr.is_null() || out_ptr.is_null() {
        return;
    }

    let obj = LatenceVoiceApo::from_iface::<2>(this);
    let st = &mut *(*obj).state.get();
    if !st.locked || st.processors.is_empty() {
        if in_ptr != out_ptr as *const f32 {
            ptr::copy_nonoverlapping(in_ptr, out_ptr, valid_frames * st.channels.max(1));
        }
        return;
    }

    // Lock-free 1-nanosecond check for live mode/slider updates from latence-voice.exe / Latence UI!
    st.sync_live_params();

    // RNNoise weights require 48 kHz; if host runs another sample rate in AI mode, gracefully run ZeroLatency0ms.
    let force_zero_lat =
        st.current_mode == ProcessingMode::Ai10ms && (st.sample_rate - 48_000.0).abs() > 100.0;

    if st.channels == 1 {
        let proc = &mut st.processors[0];
        let saved_mode = proc.mode;
        if force_zero_lat {
            proc.mode = ProcessingMode::ZeroLatency0ms;
        }
        proc.process_raw(in_ptr, out_ptr, valid_frames);
        if force_zero_lat {
            proc.mode = saved_mode;
        }
    } else {
        let ch_count = st.channels;
        let frames = valid_frames.min(st.scratch.len());
        for c in 0..ch_count {
            for f in 0..frames {
                *st.scratch.get_unchecked_mut(f) = *in_ptr.add(f * ch_count + c);
            }
            let proc = &mut st.processors[c];
            let saved_mode = proc.mode;
            if force_zero_lat {
                proc.mode = ProcessingMode::ZeroLatency0ms;
            }
            let sptr = st.scratch.as_mut_ptr();
            proc.process_raw(sptr, sptr, frames);
            if force_zero_lat {
                proc.mode = saved_mode;
            }
            for f in 0..frames {
                *out_ptr.add(f * ch_count + c) = *st.scratch.get_unchecked(f);
            }
        }
    }
}

unsafe extern "system" fn rt_calc_input_frames(_this: *mut c_void, out_frames: u32) -> u32 {
    out_frames
}

unsafe extern "system" fn rt_calc_output_frames(_this: *mut c_void, in_frames: u32) -> u32 {
    in_frames
}

// --- IAudioSystemEffects2 methods (offset 3) ---

unsafe extern "system" fn fx2_get_effects_list(
    _this: *mut c_void,
    pp_effects_ids: *mut *mut GUID,
    pc_effects: *mut u32,
    _event: HANDLE,
) -> HRESULT {
    if pp_effects_ids.is_null() || pc_effects.is_null() {
        return E_POINTER;
    }
    *pp_effects_ids = ptr::null_mut();
    *pc_effects = 0;
    S_OK
}

// --- Static COM VTables ---

static VTBL_APO: IAudioProcessingObject_Vtbl = IAudioProcessingObject_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: qi_thunk::<0>,
        AddRef: addref_thunk::<0>,
        Release: release_thunk::<0>,
    },
    Reset: apo_reset,
    GetLatency: apo_get_latency,
    GetRegistrationProperties: apo_get_reg_props,
    Initialize: apo_initialize,
    IsInputFormatSupported: apo_is_input_supported,
    IsOutputFormatSupported: apo_is_output_supported,
    GetInputChannelCount: apo_get_input_channel_count,
};

static VTBL_CFG: IAudioProcessingObjectConfiguration_Vtbl =
    IAudioProcessingObjectConfiguration_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: qi_thunk::<1>,
            AddRef: addref_thunk::<1>,
            Release: release_thunk::<1>,
        },
        LockForProcess: cfg_lock_for_process,
        UnlockForProcess: cfg_unlock_for_process,
    };

static VTBL_RT: IAudioProcessingObjectRT_Vtbl = IAudioProcessingObjectRT_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: qi_thunk::<2>,
        AddRef: addref_thunk::<2>,
        Release: release_thunk::<2>,
    },
    APOProcess: rt_apo_process,
    CalcInputFrames: rt_calc_input_frames,
    CalcOutputFrames: rt_calc_output_frames,
};

static VTBL_FX2: IAudioSystemEffects2_Vtbl = IAudioSystemEffects2_Vtbl {
    base__: IAudioSystemEffects_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: qi_thunk::<3>,
            AddRef: addref_thunk::<3>,
            Release: release_thunk::<3>,
        },
    },
    GetEffectsList: fx2_get_effects_list,
};

static VTBL_ND_UNK: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: nd_qi_thunk,
    AddRef: nd_addref_thunk,
    Release: nd_release_thunk,
};

// ---------------------------------------------------------------------------
// IClassFactory + COM DLL Entrypoints
// ---------------------------------------------------------------------------

#[implement(IClassFactory)]
struct ApoClassFactory;

impl IClassFactory_Impl for ApoClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: windows::core::Ref<'_, IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        if ppvobject.is_null() || riid.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *ppvobject = ptr::null_mut() };
        let outer_raw = match punkouter.as_ref() {
            Some(outer) => {
                // COM aggregation spec: outer caller MUST request IID_IUnknown
                if unsafe { *riid } != IUnknown::IID {
                    return Err(CLASS_E_NOAGGREGATION.into());
                }
                outer.as_raw()
            }
            None => ptr::null_mut(),
        };
        unsafe {
            let obj = LatenceVoiceApo::create_with_path(LIVE_PARAMS_PATH.to_string(), outer_raw);
            let hr = (*obj).non_delegating_qi(riid, ppvobject);
            LatenceVoiceApo::release(obj); // QI added a ref on success; drop creation ref
            hr.ok()
        }
    }

    fn LockServer(&self, flock: BOOL) -> windows::core::Result<()> {
        if flock.as_bool() {
            SERVER_LOCKS.fetch_add(1, Ordering::Relaxed);
        } else {
            SERVER_LOCKS.fetch_sub(1, Ordering::Relaxed);
        }
        Ok(())
    }
}

#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() || rclsid.is_null() || riid.is_null() {
        return E_POINTER;
    }
    *ppv = ptr::null_mut();
    if *rclsid != CLSID_LATENCE_VOICE_APO {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory: IClassFactory = ApoClassFactory.into();
    let raw_unk = factory.as_raw();
    let vtbl = *(raw_unk as *const *const IUnknown_Vtbl);
    ((*vtbl).QueryInterface)(raw_unk, riid, ppv)
}

#[no_mangle]
pub unsafe extern "system" fn DllCanUnloadNow() -> HRESULT {
    if LIVE_OBJECTS.load(Ordering::Acquire) == 0 && SERVER_LOCKS.load(Ordering::Acquire) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::ManuallyDrop;
    use windows::Win32::Media::Audio::Apo::APO_CONNECTION_BUFFER_TYPE_ALLOCATED;
    use windows::Win32::System::Com::CoTaskMemFree;

    #[implement(IAudioMediaType)]
    struct Pcm24TestMediaType {
        wfx: WAVEFORMATEX,
        u: UNCOMPRESSEDAUDIOFORMAT,
    }

    impl Pcm24TestMediaType {
        fn new_mono_48k() -> IAudioMediaType {
            let mut wfx: WAVEFORMATEX = unsafe { core::mem::zeroed() };
            wfx.wFormatTag = 1; // PCM
            wfx.nChannels = 1;
            wfx.nSamplesPerSec = 48000;
            wfx.wBitsPerSample = 24;
            wfx.nBlockAlign = 3;
            wfx.nAvgBytesPerSec = 48000 * 3;
            let u = UNCOMPRESSEDAUDIOFORMAT {
                guidFormatType: GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71), // PCM
                dwSamplesPerFrame: 1,
                dwBytesPerSampleContainer: 3,
                dwValidBitsPerSample: 24,
                fFramesPerSecond: 48000.0,
                dwChannelMask: 4,
            };
            Self { wfx, u }.into()
        }
    }

    impl IAudioMediaType_Impl for Pcm24TestMediaType_Impl {
        fn IsCompressedFormat(&self) -> windows::core::Result<BOOL> {
            Ok(BOOL(0))
        }
        fn IsEqual(&self, _: windows::core::Ref<'_, IAudioMediaType>) -> windows::core::Result<u32> {
            Ok(0)
        }
        fn GetAudioFormat(&self) -> *mut WAVEFORMATEX {
            &self.wfx as *const WAVEFORMATEX as *mut WAVEFORMATEX
        }
        fn GetUncompressedAudioFormat(
            &self,
            dst: *mut UNCOMPRESSEDAUDIOFORMAT,
        ) -> windows::core::Result<()> {
            unsafe { *dst = self.u };
            Ok(())
        }
    }

    #[test]
    fn com_apo_full_lifecycle_and_hot_reload() {
        unsafe {
            // 1. Create temp params.bin for hot-reload verification
            let tmp_path = std::env::temp_dir().join("latence_voice_apo_test_params.bin");
            let mut lp = LiveParams::default();
            lp.seq = 2; // even = stable
            lp.mode = ProcessingMode::ZeroLatency0ms as u32;
            lp.vad_threshold = 0.0; // gate off for exact 0-sample impulse check
            lp.hpf_hz = 0.0;
            lp.gain_db = 0.0;
            let bytes = core::slice::from_raw_parts(
                &lp as *const LiveParams as *const u8,
                core::mem::size_of::<LiveParams>(),
            );
            std::fs::write(&tmp_path, bytes).unwrap();

            // 2. Test DllGetClassObject + IClassFactory
            let mut factory_raw: *mut c_void = ptr::null_mut();
            let hr = DllGetClassObject(
                &CLSID_LATENCE_VOICE_APO,
                &IClassFactory::IID,
                &mut factory_raw,
            );
            assert_eq!(hr, S_OK);
            let factory = IClassFactory::from_raw(factory_raw);
            let apo_from_cf: IAudioProcessingObject = factory.CreateInstance(None).unwrap();
            drop(apo_from_cf);
            drop(factory);

            // 3. Test custom params path instance through all 5 COM interfaces
            let raw_obj =
                LatenceVoiceApo::create_with_path(tmp_path.to_string_lossy().into(), ptr::null_mut());
            let mut p_apo: *mut c_void = ptr::null_mut();
            assert_eq!(
                (*raw_obj).non_delegating_qi(&IAudioProcessingObject::IID, &mut p_apo),
                S_OK
            );
            LatenceVoiceApo::release(raw_obj);
            let apo = IAudioProcessingObject::from_raw(p_apo);

            let cfg: IAudioProcessingObjectConfiguration = apo.cast().unwrap();
            let rt: IAudioProcessingObjectRT = apo.cast().unwrap();
            let _fx1: IAudioSystemEffects = apo.cast().unwrap();
            let fx2: IAudioSystemEffects2 = apo.cast().unwrap();

            // Registration properties check
            let reg = apo.GetRegistrationProperties().unwrap();
            assert_eq!((*reg).clsid, CLSID_LATENCE_VOICE_APO);
            assert_eq!((*reg).Flags.0, LATENCE_APO_FLAGS);
            CoTaskMemFree(Some(reg as *const c_void));

            // GetEffectsList check
            let mut eff_ptr: *mut GUID = ptr::null_mut();
            let mut eff_cnt: u32 = 99;
            fx2.GetEffectsList(&mut eff_ptr, &mut eff_cnt, HANDLE::default()).unwrap();
            assert_eq!(eff_cnt, 0);

            // Format negotiation: 24-bit PCM must return S_FALSE + suggest Float32!
            let pcm24 = Pcm24TestMediaType::new_mono_48k();
            let mut sug_raw: *mut c_void = ptr::null_mut();
            let hr_pcm = check_format_supported(ptr::null_mut(), pcm24.as_raw(), &mut sug_raw);
            assert_eq!(hr_pcm, S_FALSE, "24-bit PCM must negotiate S_FALSE -> Float32");
            let sug_f32 = IAudioMediaType::from_raw(sug_raw);
            let mut u_sug = UNCOMPRESSEDAUDIOFORMAT::default();
            sug_f32.GetUncompressedAudioFormat(&mut u_sug).unwrap();
            assert_eq!(u_sug.guidFormatType, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT);
            assert_eq!(u_sug.dwBytesPerSampleContainer, 4);

            // Format negotiation: Float32 must return S_OK!
            let mut ok_raw: *mut c_void = ptr::null_mut();
            let hr_f32 = check_format_supported(ptr::null_mut(), sug_f32.as_raw(), &mut ok_raw);
            assert_eq!(hr_f32, S_OK);
            let _ok_mt = IAudioMediaType::from_raw(ok_raw);

            // LockForProcess
            let desc = APO_CONNECTION_DESCRIPTOR {
                Type: APO_CONNECTION_BUFFER_TYPE_ALLOCATED,
                pBuffer: 0,
                u32MaxFrameCount: 480,
                pFormat: ManuallyDrop::new(Some(sug_f32.clone())),
                u32Signature: 0,
            };
            let p_desc: *const APO_CONNECTION_DESCRIPTOR = &desc;
            cfg.LockForProcess(&[p_desc], &[p_desc]).unwrap();
            assert_eq!(apo.GetLatency().unwrap(), 0, "ZeroLatency0ms must report 0 HNSTIME");

            // Process 480 samples in-place in ZeroLatency0ms mode -> exact 0-sample latency!
            let mut audio = vec![0.0f32; 480];
            audio[100] = 0.5;
            let mut prop = APO_CONNECTION_PROPERTY {
                pBuffer: audio.as_mut_ptr() as usize,
                u32ValidFrameCount: 480,
                u32BufferFlags: BUFFER_VALID,
                u32Signature: 0,
            };
            let p_in: *const APO_CONNECTION_PROPERTY = &prop;
            let mut p_out: *mut APO_CONNECTION_PROPERTY = &mut prop;
            rt.APOProcess(1, &p_in, 1, &mut p_out);
            assert!((audio[100] - 0.5).abs() < 1e-4, "ZeroLatency0ms must pass sample 100 on sample 100!");

            // Live hot-reload to AI 10 ms mode without unlocking (in-place write without truncation!)
            lp.mode = ProcessingMode::Ai10ms as u32;
            latence_voice_dsp::write_live_params(&tmp_path, &lp).unwrap();
            assert_eq!(apo.GetLatency().unwrap(), 100_000, "Hot-reloaded Ai10ms must report 10 ms");

            cfg.UnlockForProcess().unwrap();
            let _ = ManuallyDrop::into_inner(desc.pFormat);
            drop(fx2);
            drop(_fx1);
            drop(rt);
            drop(cfg);
            drop(apo);
            assert_eq!(DllCanUnloadNow(), S_OK, "All COM objects must be cleanly released");
            let _ = std::fs::remove_file(&tmp_path);
        }
    }

    #[test]
    fn com_aggregation_refcount_balance() {
        #[repr(C)]
        struct MockOuter {
            vtbl: *const IUnknown_Vtbl,
            refs: AtomicU32,
        }
        unsafe extern "system" fn outer_qi(
            _this: *mut c_void,
            _riid: *const GUID,
            ppv: *mut *mut c_void,
        ) -> HRESULT {
            *ppv = ptr::null_mut();
            E_NOINTERFACE
        }
        unsafe extern "system" fn outer_addref(this: *mut c_void) -> u32 {
            let m = &*(this as *const MockOuter);
            m.refs.fetch_add(1, Ordering::Relaxed) + 1
        }
        unsafe extern "system" fn outer_release(this: *mut c_void) -> u32 {
            let m = &*(this as *const MockOuter);
            let prev = m.refs.fetch_sub(1, Ordering::Relaxed);
            assert!(prev >= 1, "Outer refcount underflow!");
            prev - 1
        }
        static OUTER_VTBL: IUnknown_Vtbl = IUnknown_Vtbl {
            QueryInterface: outer_qi,
            AddRef: outer_addref,
            Release: outer_release,
        };

        unsafe {
            let outer = Box::new(MockOuter {
                vtbl: &OUTER_VTBL,
                refs: AtomicU32::new(1),
            });
            let outer_ptr = &*outer as *const MockOuter as *mut c_void;

            // Create aggregated APO requesting IID_IUnknown
            let obj = LatenceVoiceApo::create_with_path(LIVE_PARAMS_PATH.to_string(), outer_ptr);
            let mut inner_unk: *mut c_void = ptr::null_mut();
            assert_eq!((*obj).non_delegating_qi(&IUnknown::IID, &mut inner_unk), S_OK);
            LatenceVoiceApo::release(obj);
            assert_eq!(outer.refs.load(Ordering::Relaxed), 1);

            // Query delegating interfaces via inner non-delegating IUnknown
            let nd_vtbl = *(inner_unk as *const *const IUnknown_Vtbl);
            let mut p_apo: *mut c_void = ptr::null_mut();
            assert_eq!(
                ((*nd_vtbl).QueryInterface)(inner_unk, &IAudioProcessingObject::IID, &mut p_apo),
                S_OK
            );
            assert_eq!(outer.refs.load(Ordering::Relaxed), 2, "QI for delegating iface must AddRef outer");

            // Releasing p_apo must decrement outer back to 1 (NOT 0!)
            let apo_vtbl = *(p_apo as *const *const IUnknown_Vtbl);
            assert_eq!(((*apo_vtbl).Release)(p_apo), 1);
            assert_eq!(outer.refs.load(Ordering::Relaxed), 1);

            // Release inner non-delegating IUnknown -> frees inner APO cleanly
            assert_eq!(((*nd_vtbl).Release)(inner_unk), 0);
            assert_eq!(outer.refs.load(Ordering::Relaxed), 1);
        }
    }
}
