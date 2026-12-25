//! Universal x64 VST 2.4 voice denoiser plugin (zero JUCE, runtime AVX2+FMA3 dispatch).
//! Works in Equalizer APO (Windows audiodg.exe), OBS Studio, Reaper, and any 64-bit VST2 host.

#![allow(non_camel_case_types, non_snake_case, dead_code)]

use core::ffi::{c_float, c_void};
use core::ptr;
use latence_voice_dsp::{ProcessingMode, VoiceProcessor, FRAME_SIZE};

const VST_MAGIC: i32 = 0x5673_7450; // 'VstP'
const EFF_FLAGS_CAN_REPLACING: i32 = 1 << 4;

type AudioMasterCallback = unsafe extern "C" fn(
    effect: *mut AEffect,
    opcode: i32,
    index: i32,
    value: isize,
    ptr: *mut c_void,
    opt: c_float,
) -> isize;

type DispatcherProc = unsafe extern "C" fn(
    effect: *mut AEffect,
    opcode: i32,
    index: i32,
    value: isize,
    ptr: *mut c_void,
    opt: c_float,
) -> isize;

type ProcessProc = unsafe extern "C" fn(
    effect: *mut AEffect,
    inputs: *const *const c_float,
    outputs: *const *mut c_float,
    sample_frames: i32,
);

type SetParameterProc = unsafe extern "C" fn(effect: *mut AEffect, index: i32, parameter: c_float);
type GetParameterProc = unsafe extern "C" fn(effect: *mut AEffect, index: i32) -> c_float;

#[repr(C)]
pub struct AEffect {
    pub magic: i32,
    pub dispatcher: DispatcherProc,
    pub process: ProcessProc,
    pub set_parameter: SetParameterProc,
    pub get_parameter: GetParameterProc,
    pub num_programs: i32,
    pub num_params: i32,
    pub num_inputs: i32,
    pub num_outputs: i32,
    pub flags: i32,
    pub resvd1: isize,
    pub resvd2: isize,
    pub initial_delay: i32,
    pub real_qualities: i32,
    pub off_qualities: i32,
    pub io_ratio: c_float,
    pub object: *mut c_void,
    pub user: *mut c_void,
    pub unique_id: i32,
    pub version: i32,
    pub process_replacing: ProcessProc,
    pub process_double_replacing: *const c_void,
    pub future: [u8; 56],
}

#[inline(always)]
fn write_cstr(dst: *mut c_void, text: &str, max_len: usize) {
    if dst.is_null() || max_len == 0 {
        return;
    }
    let bytes = text.as_bytes();
    let n = bytes.len().min(max_len - 1);
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), dst as *mut u8, n);
        *(dst as *mut u8).add(n) = 0;
    }
}

unsafe extern "C" fn dispatcher(
    effect: *mut AEffect,
    opcode: i32,
    index: i32,
    value: isize,
    ptr_arg: *mut c_void,
    opt: c_float,
) -> isize {
    if effect.is_null() {
        return 0;
    }
    let state_ptr = (*effect).object as *mut VoiceProcessor;
    match opcode {
        0 => 0, // effOpen
        1 => {
            // effClose
            if !state_ptr.is_null() {
                drop(Box::from_raw(state_ptr));
                (*effect).object = ptr::null_mut();
            }
            drop(Box::from_raw(effect));
            0
        }
        6 => {
            // effGetParamLabel
            match index {
                0 => write_cstr(ptr_arg, "%", 8),
                1 => write_cstr(ptr_arg, "ms", 8),
                2 => write_cstr(ptr_arg, "Hz", 8),
                3 => write_cstr(ptr_arg, "dB", 8),
                4 => write_cstr(ptr_arg, "", 8),
                _ => write_cstr(ptr_arg, "", 8),
            }
            0
        }
        7 => {
            // effGetParamDisplay
            if !state_ptr.is_null() {
                let st = &*state_ptr;
                let s = match index {
                    0 => format!("{:.0}", st.vad_threshold * 100.0),
                    1 => format!("{:.0}", st.grace_param * 500.0),
                    2 => format!("{:.0}", st.hpf_param * 200.0),
                    3 => format!("+{:.1}", st.gain_param * 12.0),
                    4 => match st.mode {
                        ProcessingMode::Ai10ms => "AI 10ms".into(),
                        ProcessingMode::ZeroLatency0ms => "Zero 0ms".into(),
                        ProcessingMode::Bypass => "Bypass".into(),
                    },
                    _ => String::new(),
                };
                write_cstr(ptr_arg, &s, 16);
            }
            0
        }
        8 => {
            // effGetParamName
            match index {
                0 => write_cstr(ptr_arg, "VAD Threshold", 32),
                1 => write_cstr(ptr_arg, "Grace Period", 32),
                2 => write_cstr(ptr_arg, "HPF Cutoff", 32),
                3 => write_cstr(ptr_arg, "Output Gain", 32),
                4 => write_cstr(ptr_arg, "Mode", 32),
                _ => write_cstr(ptr_arg, "", 32),
            }
            0
        }
        10 => {
            // effSetSampleRate
            if !state_ptr.is_null() {
                (*state_ptr).set_sample_rate(opt);
            }
            0
        }
        12 => {
            // effMainsChanged
            if !state_ptr.is_null() && value == 0 {
                (*state_ptr).reset();
            }
            0
        }
        14 => 1, // kPlugCategEffect
        45 => {
            write_cstr(ptr_arg, "Latence Voice", 32);
            1
        }
        47 => {
            write_cstr(ptr_arg, "Latence Labs", 64);
            1
        }
        48 => {
            write_cstr(ptr_arg, "Latence Voice AVX2 Denoiser", 64);
            1
        }
        49 => 200, // v0.2.0
        58 => 2400,
        _ => 0,
    }
}

unsafe extern "C" fn set_parameter(effect: *mut AEffect, index: i32, parameter: c_float) {
    if effect.is_null() {
        return;
    }
    let state_ptr = (*effect).object as *mut VoiceProcessor;
    if state_ptr.is_null() {
        return;
    }
    let st = &mut *state_ptr;
    let p = parameter.clamp(0.0, 1.0);
    match index {
        0 => {
            st.vad_threshold = p;
            st.update_coeffs();
        }
        1 => {
            st.grace_param = p;
            st.update_coeffs();
        }
        2 => {
            st.hpf_param = p;
            st.update_coeffs();
        }
        3 => {
            st.gain_param = p;
            st.update_coeffs();
        }
        4 => {
            st.mode = if p < 0.33 {
                ProcessingMode::Ai10ms
            } else if p < 0.67 {
                ProcessingMode::ZeroLatency0ms
            } else {
                ProcessingMode::Bypass
            };
            (*effect).initial_delay = match st.mode {
                ProcessingMode::Ai10ms => FRAME_SIZE as i32,
                ProcessingMode::ZeroLatency0ms | ProcessingMode::Bypass => 0,
            };
        }
        _ => {}
    }
}

unsafe extern "C" fn get_parameter(effect: *mut AEffect, index: i32) -> c_float {
    if effect.is_null() {
        return 0.0;
    }
    let state_ptr = (*effect).object as *mut VoiceProcessor;
    if state_ptr.is_null() {
        return 0.0;
    }
    let st = &*state_ptr;
    match index {
        0 => st.vad_threshold,
        1 => st.grace_param,
        2 => st.hpf_param,
        3 => st.gain_param,
        4 => match st.mode {
            ProcessingMode::Ai10ms => 0.0,
            ProcessingMode::ZeroLatency0ms => 0.5,
            ProcessingMode::Bypass => 1.0,
        },
        _ => 0.0,
    }
}

unsafe extern "C" fn process_replacing(
    effect: *mut AEffect,
    inputs: *const *const c_float,
    outputs: *const *mut c_float,
    sample_frames: i32,
) {
    if effect.is_null() || inputs.is_null() || outputs.is_null() || sample_frames <= 0 {
        return;
    }
    let state_ptr = (*effect).object as *mut VoiceProcessor;
    if state_ptr.is_null() {
        return;
    }
    let in0 = *inputs;
    let out0 = *outputs;
    if in0.is_null() || out0.is_null() {
        return;
    }
    (*state_ptr).process_raw(in0, out0, sample_frames as usize);
}

fn create_effect() -> *mut AEffect {
    let state = Box::new(VoiceProcessor::new());
    let eff = Box::new(AEffect {
        magic: VST_MAGIC,
        dispatcher,
        process: process_replacing,
        set_parameter,
        get_parameter,
        num_programs: 0,
        num_params: 5,
        num_inputs: 1,
        num_outputs: 1,
        flags: EFF_FLAGS_CAN_REPLACING,
        resvd1: 0,
        resvd2: 0,
        initial_delay: FRAME_SIZE as i32,
        real_qualities: 0,
        off_qualities: 0,
        io_ratio: 1.0,
        object: Box::into_raw(state) as *mut c_void,
        user: ptr::null_mut(),
        unique_id: 0x4C56_3031, // 'LV01'
        version: 200,
        process_replacing,
        process_double_replacing: ptr::null(),
        future: [0u8; 56],
    });
    Box::into_raw(eff)
}

#[no_mangle]
pub unsafe extern "C" fn VSTPluginMain(_cb: AudioMasterCallback) -> *mut AEffect {
    create_effect()
}

#[cfg(not(test))]
#[no_mangle]
pub unsafe extern "C" fn main(_cb: AudioMasterCallback) -> *mut AEffect {
    create_effect()
}
