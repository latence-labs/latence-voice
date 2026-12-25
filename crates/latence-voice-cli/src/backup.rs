use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const FENCE_START: &str = "# >>> latence-voice (managed block - do not edit manually)";
pub const FENCE_END: &str = "# <<< latence-voice";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SavedRegValue {
    Absent,
    String(String),
    MultiString(Vec<String>),
    Dword(u32),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointBackup {
    pub guid: String,
    pub friendly_name: String,
    pub flow: String, // "Capture" | "Render"
    pub fx_values: BTreeMap<String, SavedRegValue>,
    pub prop_values: BTreeMap<String, SavedRegValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupSnapshot {
    pub version: u32,
    pub timestamp_utc: String,
    #[serde(default)]
    pub install_kind: String, // "native-apo" | "eqapo"
    pub capture: EndpointBackup,
    pub render: Option<EndpointBackup>,
    pub child_apo_existed: bool,
    pub original_config_txt: Option<String>,
    pub user_ducking_prev: SavedRegValue,
    pub sidetone_was_muted: Option<bool>,
    pub sidetone_endpoint_guid: Option<String>,
    pub installed_dll_path: String,
}

pub fn backup_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("latence-voice")
}

pub fn backup_file_path() -> PathBuf {
    backup_dir().join("backup.json")
}

pub fn save_backup(snap: &BackupSnapshot) -> Result<PathBuf, String> {
    let dir = backup_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("Cannot create backup dir: {e}"))?;
    let path = backup_file_path();
    let json = serde_json::to_string_pretty(snap).map_err(|e| format!("Serialize backup: {e}"))?;
    fs::write(&path, json).map_err(|e| format!("Write backup: {e}"))?;
    Ok(path)
}

pub fn load_backup() -> Result<Option<BackupSnapshot>, String> {
    let path = backup_file_path();
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path).map_err(|e| format!("Read backup: {e}"))?;
    let snap: BackupSnapshot =
        serde_json::from_str(&raw).map_err(|e| format!("Parse backup JSON: {e}"))?;
    Ok(Some(snap))
}

pub fn remove_backup_file() -> Result<(), String> {
    let path = backup_file_path();
    if path.exists() {
        fs::remove_file(&path).map_err(|e| format!("Delete backup file: {e}"))?;
    }
    Ok(())
}

/// Build the managed Equalizer APO `config.txt` block scoped strictly to the selected microphone GUID.
pub fn build_managed_block(
    mic_guid: &str,
    dll_path: &Path,
    vad_pct: f32,
    grace_ms: f32,
    hpf_hz: f32,
    gain_db: f32,
) -> String {
    let vad_norm = (vad_pct / 100.0).clamp(0.0, 1.0);
    let grace_norm = (grace_ms / 500.0).clamp(0.0, 1.0);
    let hpf_norm = (hpf_hz / 200.0).clamp(0.0, 1.0);
    let gain_norm = (gain_db / 12.0).clamp(0.0, 1.0);
    let dll = dll_path.display();
    format!(
        "{FENCE_START}\n\
Device: {mic_guid}\n\
Stage: capture\n\
VSTPlugin: Library \"{dll}\" \"VAD Threshold\" {vad_norm:.3} \"Grace Period\" {grace_norm:.3} \"HPF Cutoff\" {hpf_norm:.3} \"Output Gain\" {gain_norm:.3}\n\
Device: all\n\
{FENCE_END}\n"
    )
}

/// Upsert our fenced block into an existing `config.txt` without clobbering unrelated user filters.
/// Also removes the stock Equalizer APO demo `Preamp: -6 dB` / `Include: example.txt` if the file
/// is still Equalizer APO's untouched factory template.
pub fn upsert_config_block(existing: Option<&str>, block: &str) -> String {
    let base = match existing {
        None => String::new(),
        Some(raw) => {
            // Detect untouched stock Equalizer APO factory template (would otherwise apply -6 dB globally!)
            let trimmed = raw.trim();
            if trimmed.starts_with("Preamp: -6 dB") && trimmed.contains("Include: example.txt") {
                String::new()
            } else {
                remove_managed_block(raw)
            }
        }
    };
    let base_trimmed = base.trim_end();
    if base_trimmed.is_empty() {
        block.to_string()
    } else {
        format!("{base_trimmed}\n\n{block}")
    }
}

pub fn remove_managed_block(raw: &str) -> String {
    let mut out = Vec::new();
    let mut inside = false;
    for line in raw.lines() {
        if line.trim() == FENCE_START {
            inside = true;
            continue;
        }
        if inside {
            if line.trim() == FENCE_END {
                inside = false;
            }
            continue;
        }
        out.push(line);
    }
    let joined = out.join("\n").trim().to_string();
    if joined.is_empty() {
        String::new()
    } else {
        format!("{joined}\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fence_upsert_and_remove_preserves_user_eq() {
        let user_cfg = "Device: Headphones\nPreamp: -2 dB\nFilter: ON PK Fc 100 Hz Gain 2 dB Q 1.0\n";
        let block = build_managed_block(
            "{11111111-2222-3333-4444-555555555555}",
            Path::new(r"C:\Program Files\EqualizerAPO\VSTPlugins\latence_voice_vst.dll"),
            80.0,
            200.0,
            80.0,
            4.0,
        );
        let merged = upsert_config_block(Some(user_cfg), &block);
        assert!(merged.contains("Device: Headphones"));
        assert!(merged.contains("latence_voice_vst.dll"));

        let removed = remove_managed_block(&merged);
        assert_eq!(removed.trim(), user_cfg.trim());
    }

    #[test]
    fn stock_eqapo_template_is_cleaned() {
        let stock = "Preamp: -6 dB\nInclude: example.txt\nGraphicEQ: 25 0; 40 0\n";
        let block = build_managed_block(
            "{aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee}",
            Path::new(r"C:\Program Files\EqualizerAPO\VSTPlugins\latence_voice_vst.dll"),
            80.0,
            200.0,
            80.0,
            4.0,
        );
        let out = upsert_config_block(Some(stock), &block);
        assert!(!out.contains("Preamp: -6 dB"));
        assert!(out.contains("latence_voice_vst.dll"));
    }
}
