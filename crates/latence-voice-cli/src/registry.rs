use crate::backup::SavedRegValue;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::process::Command;
use windows::core::PCWSTR;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
    KEY_CREATE_SUB_KEY, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_MULTI_SZ,
    REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE,
};

pub const EQAPO_PREMIX_CLSID: &str = "{EACD2258-FCAC-4FF4-B36D-419E924A6D79}";
pub const LATENCE_APO_CLSID: &str = "{7A41E9C0-4C4E-4B1B-9F2A-8E5D1A70C301}";
pub const LATENCE_APO_DIR: &str = r"C:\Program Files\LatenceVoice";
pub const IID_IAUDIO_PROCESSING_OBJECT: &str = "{FD7F2B29-24D0-4B5C-B177-592C39F9CA10}";
pub const PKEY_FX_ASSOCIATION: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},0";
pub const PKEY_FX_SFX_CLSID: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},5";
pub const PKEY_SFX_MODES: &str = "{d3993a3f-99c2-4402-b5ec-a92a0367664b},5";
pub const PKEY_DISABLE_SYSFX: &str = "{1da5d803-d492-4edd-8c23-e0c0ffee7f0e},5";
pub const PKEY_ALLOW_EXCLUSIVE: &str = "{b3f8fa53-0004-438e-9003-51a46e139bfc},3";
pub const PKEY_EXCLUSIVE_PRIORITY: &str = "{b3f8fa53-0004-438e-9003-51a46e139bfc},4";

pub const CAPTURE_PROCESSING_MODES: &[&str] = &[
    "{C18E2F7E-933D-4965-B7D1-1EEF228D2AF3}", // DEFAULT
    "{FC1CFC9B-B9D6-4CFA-B5E0-4BB2166878B2}", // COMMUNICATIONS
    "{9E90EA20-B493-4FD1-A1A8-7E1361A956CF}", // SPEECH
];

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn open_key(root: HKEY, subkey: &str, access: REG_SAM_FLAGS) -> Result<HKEY, String> {
    let w = to_wide(subkey);
    let mut h = HKEY::default();
    let err = unsafe { RegOpenKeyExW(root, PCWSTR(w.as_ptr()), Some(0), access, &mut h) };
    if err != ERROR_SUCCESS {
        return Err(format!("RegOpenKeyExW({subkey}) failed: {err:?}"));
    }
    Ok(h)
}

fn create_key(root: HKEY, subkey: &str, access: REG_SAM_FLAGS) -> Result<HKEY, String> {
    let w = to_wide(subkey);
    let mut h = HKEY::default();
    let err = unsafe {
        RegCreateKeyExW(
            root,
            PCWSTR(w.as_ptr()),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            access,
            None,
            &mut h,
            None,
        )
    };
    if err != ERROR_SUCCESS {
        return Err(format!("RegCreateKeyExW({subkey}) failed: {err:?}"));
    }
    Ok(h)
}

pub fn read_value(root: HKEY, subkey: &str, name: &str) -> SavedRegValue {
    let Ok(h) = open_key(root, subkey, KEY_QUERY_VALUE) else {
        return SavedRegValue::Absent;
    };
    let wname = to_wide(name);
    let mut vtype = REG_VALUE_TYPE::default();
    let mut size: u32 = 0;
    let err = unsafe {
        RegQueryValueExW(
            h,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut vtype),
            None,
            Some(&mut size),
        )
    };
    if err != ERROR_SUCCESS || size == 0 {
        unsafe { let _ = RegCloseKey(h); }
        return SavedRegValue::Absent;
    }
    let mut buf = vec![0u8; size as usize];
    let err2 = unsafe {
        RegQueryValueExW(
            h,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut vtype),
            Some(buf.as_mut_ptr()),
            Some(&mut size),
        )
    };
    unsafe { let _ = RegCloseKey(h); }
    if err2 != ERROR_SUCCESS {
        return SavedRegValue::Absent;
    }
    match vtype {
        REG_DWORD if buf.len() >= 4 => {
            SavedRegValue::Dword(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]))
        }
        REG_SZ => {
            let u16s: Vec<u16> = buf
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let end = u16s.iter().position(|&c| c == 0).unwrap_or(u16s.len());
            SavedRegValue::String(String::from_utf16_lossy(&u16s[..end]))
        }
        REG_MULTI_SZ => {
            let u16s: Vec<u16> = buf
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let items: Vec<String> = u16s
                .split(|&c| c == 0)
                .filter(|s| !s.is_empty())
                .map(String::from_utf16_lossy)
                .collect();
            SavedRegValue::MultiString(items)
        }
        _ => SavedRegValue::Absent,
    }
}

pub fn write_value(
    root: HKEY,
    subkey: &str,
    name: &str,
    val: &SavedRegValue,
    create_if_missing: bool,
) -> Result<(), String> {
    let h = if create_if_missing {
        create_key(root, subkey, KEY_SET_VALUE | KEY_QUERY_VALUE | KEY_CREATE_SUB_KEY)?
    } else {
        open_key(root, subkey, KEY_SET_VALUE | KEY_QUERY_VALUE)?
    };
    let wname = to_wide(name);
    let res = match val {
        SavedRegValue::Absent => {
            let _ = unsafe { RegDeleteValueW(h, PCWSTR(wname.as_ptr())) };
            Ok(())
        }
        SavedRegValue::Dword(v) => {
            let bytes = v.to_le_bytes();
            let err = unsafe { RegSetValueExW(h, PCWSTR(wname.as_ptr()), Some(0), REG_DWORD, Some(&bytes)) };
            if err == ERROR_SUCCESS { Ok(()) } else { Err(format!("RegSetValueExW({name}) failed: {err:?}")) }
        }
        SavedRegValue::String(s) => {
            let w = to_wide(s);
            let bytes: &[u8] = unsafe {
                core::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 2)
            };
            let err = unsafe { RegSetValueExW(h, PCWSTR(wname.as_ptr()), Some(0), REG_SZ, Some(bytes)) };
            if err == ERROR_SUCCESS { Ok(()) } else { Err(format!("RegSetValueExW({name}) failed: {err:?}")) }
        }
        SavedRegValue::MultiString(list) => {
            let mut w: Vec<u16> = Vec::new();
            for item in list {
                w.extend(OsStr::new(item).encode_wide());
                w.push(0);
            }
            w.push(0);
            let bytes: &[u8] = unsafe {
                core::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 2)
            };
            let err = unsafe { RegSetValueExW(h, PCWSTR(wname.as_ptr()), Some(0), REG_MULTI_SZ, Some(bytes)) };
            if err == ERROR_SUCCESS { Ok(()) } else { Err(format!("RegSetValueExW({name}) failed: {err:?}")) }
        }
    };
    unsafe { let _ = RegCloseKey(h); }
    res
}

pub fn key_exists(root: HKEY, subkey: &str) -> bool {
    if let Ok(h) = open_key(root, subkey, KEY_QUERY_VALUE) {
        unsafe { let _ = RegCloseKey(h); }
        true
    } else {
        false
    }
}

pub fn delete_tree(root: HKEY, subkey: &str) {
    let w = to_wide(subkey);
    unsafe {
        let _ = RegDeleteTreeW(root, PCWSTR(w.as_ptr()));
    }
}

pub fn mmdevice_fx_subkey(flow: &str, guid: &str) -> String {
    format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\{flow}\{guid}\FxProperties")
}

pub fn mmdevice_props_subkey(flow: &str, guid: &str) -> String {
    format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\{flow}\{guid}\Properties")
}

pub fn child_apo_subkey(guid: &str) -> String {
    format!(r"SOFTWARE\EqualizerAPO\Child APOs\{guid}")
}

pub fn eqapo_install_path() -> Option<String> {
    match read_value(HKEY_LOCAL_MACHINE, r"SOFTWARE\EqualizerAPO", "InstallPath") {
        SavedRegValue::String(s) if !s.is_empty() => Some(s),
        _ => {
            let default = r"C:\Program Files\EqualizerAPO";
            std::path::Path::new(default).exists().then(|| default.to_string())
        }
    }
}

pub fn read_user_ducking() -> SavedRegValue {
    read_value(
        HKEY_CURRENT_USER,
        r"Software\Microsoft\Multimedia\Audio",
        "UserDuckingPreference",
    )
}

pub fn write_user_ducking(val: &SavedRegValue) -> Result<(), String> {
    write_value(
        HKEY_CURRENT_USER,
        r"Software\Microsoft\Multimedia\Audio",
        "UserDuckingPreference",
        val,
        true,
    )
}

pub fn is_elevated() -> bool {
    // Quick reliable test: can we open HKLM\SOFTWARE\EqualizerAPO or MMDevices with KEY_SET_VALUE?
    if let Ok(h) = open_key(
        HKEY_LOCAL_MACHINE,
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio",
        KEY_SET_VALUE,
    ) {
        unsafe { let _ = RegCloseKey(h); }
        true
    } else {
        false
    }
}

pub fn restart_audiosrv() -> Result<(), String> {
    // Use Stop-Service -Force followed by Start-Service Audiosrv (NOT Restart-Service!),
    // because Restart-Service attempts to restart disabled dependent OEM services (e.g.
    // RtkAudioUniversalService) and fails leaving Audiosrv stopped.
    let status = Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "Stop-Service -Name Audiosrv -Force -ErrorAction SilentlyContinue; Start-Sleep -Milliseconds 300; Start-Service -Name Audiosrv",
        ])
        .status()
        .map_err(|e| format!("Failed to restart Audiosrv: {e}"))?;
    if !status.success() {
        return Err("Start-Service Audiosrv failed (run as Administrator)".to_string());
    }
    std::thread::sleep(std::time::Duration::from_millis(1200));
    Ok(())
}

pub fn grant_audiodg_read_acl(dll_path: &std::path::Path) {
    let p = dll_path.to_string_lossy().to_string();
    let _ = Command::new("icacls")
        .args([
            &p,
            "/grant",
            "*S-1-5-19:(RX)",
            "/grant",
            "*S-1-5-32-545:(RX)",
            "/grant",
            "*S-1-15-2-1:(RX)",
        ])
        .output();
}

pub fn grant_params_acl(params_path: &std::path::Path) {
    let p = params_path.to_string_lossy().to_string();
    // LOCAL SERVICE (audiodg.exe) gets RX (traverse dir + read file); Authenticated Users get M for admin-free hot-reload!
    let _ = Command::new("icacls")
        .args([
            &p,
            "/grant",
            "*S-1-5-19:(RX)",
            "/grant",
            "*S-1-5-11:(M)",
            "/grant",
            "*S-1-15-2-1:(RX)",
        ])
        .output();
}

pub fn register_native_apo_com(dll_path: &std::path::Path) -> Result<(), String> {
    let clsid_key = format!(r"SOFTWARE\Classes\CLSID\{LATENCE_APO_CLSID}");
    let inproc_key = format!(r"{clsid_key}\InprocServer32");
    let apo_key = format!(
        r"SOFTWARE\Classes\AudioEngine\AudioProcessingObjects\{LATENCE_APO_CLSID}"
    );
    let dll_str = dll_path.to_string_lossy().to_string();

    write_value(
        HKEY_LOCAL_MACHINE,
        &clsid_key,
        "",
        &SavedRegValue::String("Latence Voice Native APO".into()),
        true,
    )?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &inproc_key,
        "",
        &SavedRegValue::String(dll_str),
        true,
    )?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &inproc_key,
        "ThreadingModel",
        &SavedRegValue::String("Both".into()),
        true,
    )?;

    write_value(
        HKEY_LOCAL_MACHINE,
        &apo_key,
        "FriendlyName",
        &SavedRegValue::String("Latence Voice Native APO".into()),
        true,
    )?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &apo_key,
        "Copyright",
        &SavedRegValue::String("Copyright (c) 2026 Latence Labs".into()),
        true,
    )?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &apo_key,
        "MajorVersion",
        &SavedRegValue::Dword(2),
        true,
    )?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &apo_key,
        "MinorVersion",
        &SavedRegValue::Dword(0),
        true,
    )?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &apo_key,
        "Flags",
        &SavedRegValue::Dword(15),
        true,
    )?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &apo_key,
        "MinInputConnections",
        &SavedRegValue::Dword(1),
        true,
    )?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &apo_key,
        "MaxInputConnections",
        &SavedRegValue::Dword(1),
        true,
    )?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &apo_key,
        "MinOutputConnections",
        &SavedRegValue::Dword(1),
        true,
    )?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &apo_key,
        "MaxOutputConnections",
        &SavedRegValue::Dword(1),
        true,
    )?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &apo_key,
        "MaxInstances",
        &SavedRegValue::Dword(u32::MAX),
        true,
    )?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &apo_key,
        "NumAPOInterfaces",
        &SavedRegValue::Dword(1),
        true,
    )?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &apo_key,
        "APOInterface0",
        &SavedRegValue::String(IID_IAUDIO_PROCESSING_OBJECT.into()),
        true,
    )?;
    Ok(())
}

pub fn unregister_native_apo_com() {
    delete_tree(
        HKEY_LOCAL_MACHINE,
        &format!(r"SOFTWARE\Classes\CLSID\{LATENCE_APO_CLSID}"),
    );
    delete_tree(
        HKEY_LOCAL_MACHINE,
        &format!(r"SOFTWARE\Classes\AudioEngine\AudioProcessingObjects\{LATENCE_APO_CLSID}"),
    );
}

pub fn is_native_apo_registered() -> bool {
    key_exists(
        HKEY_LOCAL_MACHINE,
        &format!(r"SOFTWARE\Classes\CLSID\{LATENCE_APO_CLSID}\InprocServer32"),
    ) && key_exists(
        HKEY_LOCAL_MACHINE,
        &format!(r"SOFTWARE\Classes\AudioEngine\AudioProcessingObjects\{LATENCE_APO_CLSID}"),
    )
}
