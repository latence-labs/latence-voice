//! Pure-Rust Windows Core Audio enumeration & hardware USB sidetone control
//! (`IMMDeviceEnumerator`, `IDeviceTopology`, `IPart`, `IAudioMute`, `IAudioVolumeLevel`).
//! Zero external dependencies (no SoundVolumeView.exe required).

use crate::backup::SavedRegValue;
use crate::registry::{
    mmdevice_fx_subkey, mmdevice_props_subkey, read_value, EQAPO_PREMIX_CLSID, LATENCE_APO_CLSID,
    PKEY_DISABLE_SYSFX, PKEY_FX_SFX_CLSID,
};
use windows::core::Interface;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioMute, IAudioVolumeLevel, IConnector, IDeviceTopology,
    IMMDevice, IMMDeviceEnumerator, IPart, MMDeviceEnumerator, DEVICE_STATE_ACTIVE, EDataFlow,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;

unsafe fn activate_part<T: Interface>(part: &IPart) -> windows::core::Result<T> {
    let mut raw: *mut core::ffi::c_void = core::ptr::null_mut();
    part.Activate(CLSCTX_ALL.0, &T::IID, Some(&mut raw))?;
    if raw.is_null() {
        return Err(windows::core::Error::empty());
    }
    Ok(T::from_raw(raw))
}

#[derive(Debug, Clone)]
pub struct AudioEndpointInfo {
    pub guid: String,
    pub flow: &'static str,
    pub friendly_name: String,
    pub is_default: bool,
    pub is_fifine_am8: bool,
    pub native_apo_bound: bool,
    pub eqapo_bound: bool,
    pub sysfx_disabled: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct SidetoneInfo {
    pub render_guid: String,
    pub device_name: String,
    pub subunit_name: String,
    pub local_id: u32,
    pub muted: bool,
    pub is_fifine_am8: bool,
}

pub struct ComGuard(bool);

impl ComGuard {
    pub fn init() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn extract_guid(endpoint_id: &str) -> String {
    // Endpoint IDs look like "{0.0.1.00000000}.{e815e73f-31e4-47b3-81c3-f82056d5672e}"
    if let Some(pos) = endpoint_id.rfind(".{") {
        endpoint_id[pos + 1..].to_lowercase()
    } else {
        endpoint_id.to_lowercase()
    }
}

unsafe fn get_prop_string(
    dev: &IMMDevice,
    key: &windows::Win32::Foundation::PROPERTYKEY,
) -> String {
    let Ok(store) = dev.OpenPropertyStore(STGM_READ) else {
        return String::new();
    };
    let Ok(pv) = store.GetValue(key) else {
        return String::new();
    };
    pv.to_string()
}

fn check_is_fifine_am8(flow: &str, guid: &str) -> bool {
    let props = mmdevice_props_subkey(flow, guid);
    if let SavedRegValue::String(v) = read_value(
        HKEY_LOCAL_MACHINE,
        &props,
        "{b3f8fa53-0004-438e-9003-51a46e139bfc},2",
    ) {
        let up = v.to_uppercase();
        return up.contains("VID_3142") && up.contains("PID_A010");
    }
    false
}

pub fn list_endpoints(is_capture: bool) -> Result<Vec<AudioEndpointInfo>, String> {
    let _com = ComGuard::init();
    let flow: EDataFlow = if is_capture { eCapture } else { eRender };
    let flow_str = if is_capture { "Capture" } else { "Render" };

    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("IMMDeviceEnumerator failed: {e}"))?;

        let default_id = enumerator
            .GetDefaultAudioEndpoint(flow, eConsole)
            .ok()
            .and_then(|d| d.GetId().ok())
            .map(|pw| {
                let s = pw.to_string().unwrap_or_default();
                CoTaskMemFree(Some(pw.0 as *const _));
                s
            })
            .unwrap_or_default();

        let coll = enumerator
            .EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("EnumAudioEndpoints failed: {e}"))?;
        let count = coll.GetCount().unwrap_or(0);
        let mut out = Vec::with_capacity(count as usize);

        for i in 0..count {
            let Ok(dev) = coll.Item(i) else { continue };
            let Ok(pw) = dev.GetId() else { continue };
            let full_id = pw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pw.0 as *const _));
            let guid = extract_guid(&full_id);
            let friendly_name = get_prop_string(&dev, &PKEY_Device_FriendlyName);

            let fx_key = mmdevice_fx_subkey(flow_str, &guid);
            let sfx_clsid = match read_value(HKEY_LOCAL_MACHINE, &fx_key, PKEY_FX_SFX_CLSID) {
                SavedRegValue::String(s) => s,
                _ => String::new(),
            };
            let native_apo_bound = sfx_clsid.eq_ignore_ascii_case(LATENCE_APO_CLSID);
            let eqapo_bound = sfx_clsid.eq_ignore_ascii_case(EQAPO_PREMIX_CLSID);
            let sysfx_disabled = match read_value(HKEY_LOCAL_MACHINE, &fx_key, PKEY_DISABLE_SYSFX) {
                SavedRegValue::Dword(v) => Some(v != 0),
                _ => None,
            };

            out.push(AudioEndpointInfo {
                is_default: full_id.eq_ignore_ascii_case(&default_id),
                is_fifine_am8: check_is_fifine_am8(flow_str, &guid),
                guid,
                flow: flow_str,
                friendly_name,
                native_apo_bound,
                eqapo_bound,
                sysfx_disabled,
            });
        }
        Ok(out)
    }
}

struct TopoNode {
    part: IPart,
    local_id: u32,
    name: String,
    has_mute: bool,
    vol_channels: Option<u32>,
    incoming: Vec<u32>,
}

unsafe fn collect_render_upstream_nodes(dev: &IMMDevice) -> Option<Vec<TopoNode>> {
    let ep_topo: IDeviceTopology = dev.Activate(CLSCTX_ALL, None).ok()?;
    let conn: IConnector = ep_topo.GetConnector(0).ok()?;
    let peer: IConnector = conn.GetConnectedTo().ok()?;
    let peer_part: IPart = peer.cast().ok()?;

    let mut nodes = Vec::<TopoNode>::new();
    let mut visited = Vec::<u32>::new();
    let mut stack = vec![peer_part];

    while let Some(part) = stack.pop() {
        let local_id = part.GetLocalId().unwrap_or(0);
        if visited.contains(&local_id) {
            continue;
        }
        visited.push(local_id);

        let name = part
            .GetName()
            .ok()
            .map(|pw| {
                let s = pw.to_string().unwrap_or_default();
                CoTaskMemFree(Some(pw.0 as *const _));
                s
            })
            .unwrap_or_default();

        let has_mute = activate_part::<IAudioMute>(&part).is_ok();
        let vol_channels = activate_part::<IAudioVolumeLevel>(&part)
            .ok()
            .and_then(|v| v.GetChannelCount().ok());

        let mut incoming_ids = Vec::new();
        if let Ok(incoming) = part.EnumPartsIncoming() {
            let n = incoming.GetCount().unwrap_or(0);
            for i in 0..n {
                if let Ok(child) = incoming.GetPart(i) {
                    if let Ok(cid) = child.GetLocalId() {
                        incoming_ids.push(cid);
                    }
                    stack.push(child);
                }
            }
        }

        nodes.push(TopoNode {
            part,
            local_id,
            name,
            has_mute,
            vol_channels,
            incoming: incoming_ids,
        });
    }
    Some(nodes)
}

/// Walk the hardware `IDeviceTopology` graph of active Render endpoints to locate
/// a USB microphone's dedicated hardware sidetone Feature Unit (e.g. FIFINE AM8 `FU 8`).
/// Windows `usbaudio.sys` splits a UAC Feature Unit into separate Mute (`IAudioMute`)
/// and Volume (`IAudioVolumeLevel`) `IPart` subunits connected in series upstream of the
/// output mixer, so we return `(mute_part, optional_paired_vol_part, name, local_id)`.
unsafe fn find_sidetone_part_on_render(
    dev: &IMMDevice,
    is_fifine_am8: bool,
) -> Option<(IPart, Option<IPart>, String, u32)> {
    let nodes = collect_render_upstream_nodes(dev)?;

    // Helper: check if a node (or an immediately adjacent node in the chain) is 1-channel (mono mic)
    // OR has a microphone/sidetone name. Never match stereo (2-channel) headphone master controls!
    let is_mono_vol = |id: u32| -> bool {
        nodes
            .iter()
            .find(|n| n.local_id == id)
            .and_then(|n| n.vol_channels)
            == Some(1)
    };
    let is_stereo_vol = |id: u32| -> bool {
        nodes
            .iter()
            .find(|n| n.local_id == id)
            .and_then(|n| n.vol_channels)
            .map(|c| c >= 2)
            .unwrap_or(false)
    };
    let is_mic_named = |s: &str| -> bool {
        let l = s.to_lowercase();
        l.contains("mic") || l.contains("sidetone") || l.contains("monitor")
    };

    for n in &nodes {
        if !n.has_mute {
            continue;
        }
        // Skip if this part itself is a multi-channel (stereo) volume/mute
        if n.vol_channels.map(|c| c >= 2).unwrap_or(false) {
            continue;
        }
        // Find adjacent volume subunit (either on same node, incoming, or outgoing neighbor)
        let paired_vol = if n.vol_channels == Some(1) {
            Some(n.part.clone())
        } else {
            nodes
                .iter()
                .find(|other| {
                    other.vol_channels == Some(1)
                        && (n.incoming.contains(&other.local_id)
                            || other.incoming.contains(&n.local_id))
                })
                .map(|other| other.part.clone())
        };

        // Check if this mute node is paired with a stereo master volume -> definitely NOT sidetone!
        let adjacent_stereo = n.incoming.iter().any(|&id| is_stereo_vol(id))
            || nodes
                .iter()
                .any(|o| o.incoming.contains(&n.local_id) && o.vol_channels.map(|c| c >= 2).unwrap_or(false));
        if adjacent_stereo {
            continue;
        }

        let adjacent_mono = n.vol_channels == Some(1)
            || n.incoming.iter().any(|&id| is_mono_vol(id))
            || nodes
                .iter()
                .any(|o| o.incoming.contains(&n.local_id) && o.vol_channels == Some(1));

        // Upstream input connector check: trace upstream from `n` to see if it originates from a Microphone input
        let mut reaches_mic_name = is_mic_named(&n.name);
        if !reaches_mic_name {
            let mut st = n.incoming.clone();
            let mut seen = Vec::new();
            while let Some(id) = st.pop() {
                if seen.contains(&id) {
                    continue;
                }
                seen.push(id);
                if let Some(anc) = nodes.iter().find(|x| x.local_id == id) {
                    if is_mic_named(&anc.name) {
                        reaches_mic_name = true;
                        break;
                    }
                    st.extend_from_slice(&anc.incoming);
                }
            }
        }

        if reaches_mic_name || (is_fifine_am8 && adjacent_mono) {
            let display_name = if n.name.is_empty() {
                "Sidetone".to_string()
            } else {
                n.name.clone()
            };
            return Some((n.part.clone(), paired_vol, display_name, n.local_id));
        }
    }
    None
}

pub fn dump_render_topology() -> Result<Vec<String>, String> {
    let _com = ComGuard::init();
    let mut lines = Vec::new();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("IMMDeviceEnumerator failed: {e}"))?;
        let coll = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("EnumAudioEndpoints failed: {e}"))?;
        let count = coll.GetCount().unwrap_or(0);
        for i in 0..count {
            let Ok(dev) = coll.Item(i) else { continue };
            let Ok(pw) = dev.GetId() else { continue };
            let full_id = pw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pw.0 as *const _));
            let guid = extract_guid(&full_id);
            let dev_name = get_prop_string(&dev, &PKEY_Device_FriendlyName);
            lines.push(format!("Render: {} ({})", dev_name, guid));
            if let Some(nodes) = collect_render_upstream_nodes(&dev) {
                for n in &nodes {
                    let mute_s = if n.has_mute {
                        let m = activate_part::<IAudioMute>(&n.part)
                            .and_then(|im| im.GetMute())
                            .map(|b| b.as_bool())
                            .unwrap_or(false);
                        format!("Mute={m}")
                    } else {
                        "-".into()
                    };
                    let vol_s = match n.vol_channels {
                        Some(ch) => format!("Vol({ch}ch)"),
                        None => "-".into(),
                    };
                    let inc: Vec<String> = n.incoming.iter().map(|id| format!("0x{id:08X}")).collect();
                    lines.push(format!(
                        "  0x{:08X} | {:<24} | {:<10} | {:<9} | in=[{}]",
                        n.local_id,
                        n.name,
                        mute_s,
                        vol_s,
                        inc.join(", ")
                    ));
                }
            }
        }
    }
    Ok(lines)
}

pub fn probe_sidetones() -> Result<Vec<SidetoneInfo>, String> {
    let _com = ComGuard::init();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("IMMDeviceEnumerator failed: {e}"))?;
        let coll = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("EnumAudioEndpoints failed: {e}"))?;
        let count = coll.GetCount().unwrap_or(0);
        let mut results = Vec::new();

        for i in 0..count {
            let Ok(dev) = coll.Item(i) else { continue };
            let Ok(pw) = dev.GetId() else { continue };
            let full_id = pw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pw.0 as *const _));
            let guid = extract_guid(&full_id);
            let is_am8 = check_is_fifine_am8("Render", &guid);
            let device_name = get_prop_string(&dev, &PKEY_Device_FriendlyName);

            if let Some((mute_part, _vol_part, sub_name, local_id)) =
                find_sidetone_part_on_render(&dev, is_am8)
            {
                if let Ok(mute) = activate_part::<IAudioMute>(&mute_part) {
                    let muted = mute.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                    results.push(SidetoneInfo {
                        render_guid: guid,
                        device_name,
                        subunit_name: sub_name,
                        local_id,
                        muted,
                        is_fifine_am8: is_am8,
                    });
                }
            }
        }
        Ok(results)
    }
}

pub fn set_sidetone_mute(target_guid: Option<&str>, mute_on: bool) -> Result<SidetoneInfo, String> {
    let _com = ComGuard::init();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("IMMDeviceEnumerator failed: {e}"))?;
        let coll = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("EnumAudioEndpoints failed: {e}"))?;
        let count = coll.GetCount().unwrap_or(0);

        for i in 0..count {
            let Ok(dev) = coll.Item(i) else { continue };
            let Ok(pw) = dev.GetId() else { continue };
            let full_id = pw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pw.0 as *const _));
            let guid = extract_guid(&full_id);
            if let Some(tg) = target_guid {
                if !guid.eq_ignore_ascii_case(tg) {
                    continue;
                }
            }
            let is_am8 = check_is_fifine_am8("Render", &guid);
            let device_name = get_prop_string(&dev, &PKEY_Device_FriendlyName);

            if let Some((mute_part, vol_part, sub_name, local_id)) =
                find_sidetone_part_on_render(&dev, is_am8)
            {
                let mute: IAudioMute = activate_part(&mute_part)
                    .map_err(|e| format!("IAudioMute activate failed: {e}"))?;
                mute.SetMute(mute_on, None)
                    .map_err(|e| format!("IAudioMute::SetMute failed: {e}"))?;

                if let Some(vp) = vol_part {
                    if let Ok(vol) = activate_part::<IAudioVolumeLevel>(&vp) {
                        let mut min_db = 0.0f32;
                        let mut max_db = 0.0f32;
                        let mut step_db = 0.0f32;
                        if vol
                            .GetLevelRange(0, &mut min_db, &mut max_db, &mut step_db)
                            .is_ok()
                        {
                            let target_db = if mute_on { min_db } else { max_db };
                            let _ = vol.SetLevel(0, target_db, None);
                        }
                    }
                }

                let verified = mute.GetMute().map(|b| b.as_bool()).unwrap_or(mute_on);
                return Ok(SidetoneInfo {
                    render_guid: guid,
                    device_name,
                    subunit_name: sub_name,
                    local_id,
                    muted: verified,
                    is_fifine_am8: is_am8,
                });
            }
        }
        Err("No USB microphone hardware sidetone subunit found on active playback devices.".into())
    }
}
