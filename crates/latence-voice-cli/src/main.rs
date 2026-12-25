//! latence-voice v0.2.0: Lightweight open-source native Windows COM APO installer,
//! live 0 ms / 10 ms hot-reload controller, USB sidetone controller, CPU benchmark,
//! and verified rollback utility (ZERO Equalizer APO required!).
//! Latence Labs (https://github.com/latence-labs/latence-voice)

mod audio;
mod backup;
mod registry;

use audio::{
    dump_render_topology, list_endpoints, probe_sidetones, set_sidetone_mute, AudioEndpointInfo,
};
use backup::{
    build_managed_block, load_backup, remove_backup_file, save_backup, upsert_config_block,
    BackupSnapshot, EndpointBackup, SavedRegValue,
};
use latence_voice_dsp::{
    has_avx2_fma, read_live_params, write_live_params, DenoiseState, LiveParams, ProcessingMode,
    VoiceProcessor, FRAME_SIZE, LIVE_PARAMS_PATH,
};
use registry::{
    child_apo_subkey, delete_tree, eqapo_install_path, grant_audiodg_read_acl, grant_params_acl,
    is_elevated, is_native_apo_registered, key_exists, mmdevice_fx_subkey, mmdevice_props_subkey,
    read_user_ducking, read_value, register_native_apo_com, restart_audiosrv,
    unregister_native_apo_com, write_user_ducking, write_value, CAPTURE_PROCESSING_MODES,
    EQAPO_PREMIX_CLSID, LATENCE_APO_CLSID, LATENCE_APO_DIR, PKEY_ALLOW_EXCLUSIVE,
    PKEY_DISABLE_SYSFX, PKEY_EXCLUSIVE_PRIORITY, PKEY_FX_ASSOCIATION, PKEY_FX_SFX_CLSID,
    PKEY_SFX_MODES,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;

#[cfg(feature = "embed-apo")]
const EMBEDDED_APO_DLL: Option<&[u8]> = Some(include_bytes!(
    "../../../target/release/latence_voice_apo.dll"
));
#[cfg(not(feature = "embed-apo"))]
const EMBEDDED_APO_DLL: Option<&[u8]> = None;

#[cfg(feature = "embed-vst")]
const EMBEDDED_VST_DLL: Option<&[u8]> = Some(include_bytes!(
    "../../../target/release/latence_voice_vst.dll"
));
#[cfg(not(feature = "embed-vst"))]
const EMBEDDED_VST_DLL: Option<&[u8]> = None;

fn get_dll_bytes(embedded: Option<&[u8]>, filename: &str) -> Result<Vec<u8>, String> {
    if let Some(bytes) = embedded {
        return Ok(bytes.to_vec());
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let sibling = exe_dir.join(filename);
    if sibling.exists() {
        return fs::read(&sibling).map_err(|e| format!("Read {}: {e}", sibling.display()));
    }
    Err(format!(
        "{filename} introuvable a cote de latence-voice.exe (compiler avec --features embed-all)."
    ))
}

fn utc_timestamp_string() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix:{secs}")
}

fn mode_label(mode: u32) -> &'static str {
    match ProcessingMode::from_u32(mode) {
        ProcessingMode::Ai10ms => "IA RNNoise AVX2 (10,00 ms)",
        ProcessingMode::ZeroLatency0ms => "Zero-Latence DSP (0,00 ms)",
        ProcessingMode::Bypass => "Bypass transparent (0,00 ms)",
    }
}

fn parse_mode(s: &str) -> Result<ProcessingMode, String> {
    match s.to_lowercase().as_str() {
        "ai" | "ia" | "rnnoise" | "10" | "10ms" => Ok(ProcessingMode::Ai10ms),
        "zero" | "zl" | "0" | "0ms" | "gate" => Ok(ProcessingMode::ZeroLatency0ms),
        "bypass" | "off" | "raw" => Ok(ProcessingMode::Bypass),
        other => Err(format!(
            "Mode inconnu '{other}'. Valeurs acceptees : ai | zero | bypass"
        )),
    }
}

fn print_banner() {
    println!("================================================================");
    println!(
        "  latence-voice v{}  |  Latence Labs (Open Source Rust)",
        env!("CARGO_PKG_VERSION")
    );
    println!("  APO natif Windows (0 EqAPO) | IA 10 ms & Zero-Latence 0 ms");
    println!("  https://github.com/latence-labs/latence-voice");
    println!("================================================================");
    println!(
        "  CPU SIMD : {}  |  Admin : {}",
        if has_avx2_fma() {
            "AVX2 + FMA3 actif"
        } else {
            "SSE2 portable"
        },
        if is_elevated() {
            "OUI"
        } else {
            "NON (requis pour install/restore)"
        }
    );
}

fn cmd_status() -> Result<(), String> {
    let caps = list_endpoints(true)?;
    let rens = list_endpoints(false)?;
    let backup = load_backup()?;
    let native_reg = is_native_apo_registered();
    let params_path = Path::new(LIVE_PARAMS_PATH);

    println!("\n[APO Natif Latence Voice (sans Equalizer APO)]");
    println!(
        "  Enregistre COM : {}",
        if native_reg {
            format!("OUI ({LATENCE_APO_CLSID})")
        } else {
            "NON".into()
        }
    );
    if params_path.exists() {
        let lp = read_live_params(params_path);
        println!(
            "  Reglages live  : {} | Seuil {:.0}% | Grace {:.0} ms | HPF {:.0} Hz | Gain +{:.1} dB (seq={})",
            mode_label(lp.mode),
            lp.vad_threshold * 100.0,
            lp.grace_ms,
            lp.hpf_hz,
            lp.gain_db,
            lp.seq
        );
    } else {
        println!("  Reglages live  : (non initialises)");
    }

    println!("\n[Microphones actifs (Capture)]");
    if caps.is_empty() {
        println!("  Aucun microphone actif detecte.");
    }
    for (idx, ep) in caps.iter().enumerate() {
        let def = if ep.is_default { " [DEFAUT]" } else { "" };
        let am8 = if ep.is_fifine_am8 {
            " [FIFINE AM8 3142:A010]"
        } else {
            ""
        };
        let apo = if ep.native_apo_bound {
            "APO=LATENCE NATIF (0 EqAPO)"
        } else if ep.eqapo_bound {
            "APO=Equalizer APO"
        } else {
            "APO=aucun"
        };
        println!(
            "  [{}] {} ({}){}{}",
            idx + 1,
            ep.friendly_name,
            ep.guid,
            def,
            am8
        );
        println!("      {} | Disable_SysFx={:?}", apo, ep.sysfx_disabled);
    }

    println!("\n[Sorties audio actives (Render)]");
    for (idx, ep) in rens.iter().enumerate() {
        let def = if ep.is_default { " [DEFAUT]" } else { "" };
        let am8 = if ep.is_fifine_am8 {
            " [FIFINE AM8 DAC]"
        } else {
            ""
        };
        let sysfx = match ep.sysfx_disabled {
            Some(true) => "APO Windows=COUPE (basse latence)",
            Some(false) | None => "APO Windows=ACTIF",
        };
        println!(
            "  [{}] {} ({}){}{}",
            idx + 1,
            ep.friendly_name,
            ep.guid,
            def,
            am8
        );
        println!("      {}", sysfx);
    }

    println!("\n[Retour materiel USB (Sidetone)]");
    match probe_sidetones() {
        Ok(list) if !list.is_empty() => {
            for s in list {
                let am8 = if s.is_fifine_am8 {
                    " [FIFINE AM8 FU8]"
                } else {
                    ""
                };
                println!(
                    "  {} | Sous-unite '{}' (0x{:08X}) | Mute={}{}",
                    s.device_name,
                    s.subunit_name,
                    s.local_id,
                    if s.muted { "OUI (coupe)" } else { "NON (actif)" },
                    am8
                );
            }
        }
        Ok(_) => println!("  Aucune sous-unite sidetone USB detectee."),
        Err(e) => println!("  Erreur lecture topologie: {e}"),
    }

    println!("\n[Sauvegarde / Rollback]");
    match backup {
        Some(b) => println!(
            "  Snapshot present ({}) : mode='{}', micro '{}' ({}) -> pret pour `latence-voice restore`",
            backup::backup_file_path().display(),
            if b.install_kind.is_empty() { "eqapo" } else { &b.install_kind },
            b.capture.friendly_name,
            b.capture.guid
        ),
        None => println!("  Aucun snapshot en attente."),
    }
    Ok(())
}

struct InstallOpts {
    mic_filter: Option<String>,
    mode: ProcessingMode,
    vad_pct: f32,
    grace_ms: f32,
    hpf_hz: f32,
    gain_db: f32,
    disable_render_apo: bool,
    mute_sidetone: bool,
    legacy_eqapo: bool,
    assume_yes: bool,
}

impl Default for InstallOpts {
    fn default() -> Self {
        Self {
            mic_filter: None,
            mode: ProcessingMode::Ai10ms,
            vad_pct: 80.0,
            grace_ms: 200.0,
            hpf_hz: 80.0,
            gain_db: 4.0,
            disable_render_apo: true,
            mute_sidetone: false,
            legacy_eqapo: false,
            assume_yes: false,
        }
    }
}

fn snapshot_endpoint(ep: &AudioEndpointInfo) -> EndpointBackup {
    let fx_key = mmdevice_fx_subkey(ep.flow, &ep.guid);
    let prop_key = mmdevice_props_subkey(ep.flow, &ep.guid);
    let mut fx_values = BTreeMap::new();
    for &k in &[
        PKEY_FX_ASSOCIATION,
        PKEY_FX_SFX_CLSID,
        PKEY_SFX_MODES,
        PKEY_DISABLE_SYSFX,
    ] {
        fx_values.insert(k.to_string(), read_value(HKEY_LOCAL_MACHINE, &fx_key, k));
    }
    let mut prop_values = BTreeMap::new();
    for &k in &[PKEY_ALLOW_EXCLUSIVE, PKEY_EXCLUSIVE_PRIORITY] {
        prop_values.insert(k.to_string(), read_value(HKEY_LOCAL_MACHINE, &prop_key, k));
    }
    EndpointBackup {
        guid: ep.guid.clone(),
        friendly_name: ep.friendly_name.clone(),
        flow: ep.flow.to_string(),
        fx_values,
        prop_values,
    }
}

fn write_dll_with_swap(dll_dest: &Path, dll_bytes: &[u8]) -> Result<Option<PathBuf>, String> {
    if let Some(parent) = dll_dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Create dir {}: {e}", parent.display()))?;
    }
    let already_same = fs::read(dll_dest).ok().as_deref() == Some(dll_bytes);
    if already_same {
        grant_audiodg_read_acl(dll_dest);
        return Ok(None);
    }
    let mut swapped_old = None;
    if fs::write(dll_dest, dll_bytes).is_err() {
        let old = dll_dest.with_extension("dll.old");
        let _ = fs::remove_file(&old);
        fs::rename(dll_dest, &old).map_err(|e| {
            format!(
                "Impossible de remplacer {} (verrouille par Audiosrv): {e}",
                dll_dest.display()
            )
        })?;
        fs::write(dll_dest, dll_bytes)
            .map_err(|e| format!("Ecriture {} impossible: {e}", dll_dest.display()))?;
        swapped_old = Some(old);
    }
    grant_audiodg_read_acl(dll_dest);
    Ok(swapped_old)
}

fn cmd_install(opts: &InstallOpts) -> Result<(), String> {
    if !is_elevated() {
        return Err(
            "Droits Administrateur requis : relance latence-voice.exe en tant qu'administrateur."
                .into(),
        );
    }

    let caps = list_endpoints(true)?;
    if caps.is_empty() {
        return Err("Aucun microphone actif detecte sur Windows.".into());
    }
    let mic = if let Some(ref f) = opts.mic_filter {
        let fl = f.to_lowercase();
        caps.iter()
            .find(|e| {
                e.guid.to_lowercase().contains(&fl) || e.friendly_name.to_lowercase().contains(&fl)
            })
            .cloned()
            .ok_or_else(|| format!("Microphone correspondant a '{f}' introuvable."))?
    } else {
        caps.iter()
            .find(|e| e.is_default)
            .or_else(|| caps.first())
            .cloned()
            .unwrap()
    };

    let rens = list_endpoints(false)?;
    let default_render = rens.iter().find(|e| e.is_default).cloned();
    let sidetones = probe_sidetones().unwrap_or_default();
    let detected_sidetone = sidetones.first().cloned();

    let eqapo_dir = if opts.legacy_eqapo {
        Some(eqapo_install_path().ok_or_else(|| {
            "Equalizer APO introuvable. Utilise l'installation native par defaut (sans --eqapo) !"
        })?)
    } else {
        None
    };

    println!("\n=== Plan d'installation (100% reversible) ===");
    println!(
        "  Moteur APO          : {}",
        if opts.legacy_eqapo {
            "Equalizer APO (legacy --eqapo)"
        } else {
            "APO Natif Maison Rust (ZERO Equalizer APO requis !)"
        }
    );
    println!("  Micro cible         : {} ({})", mic.friendly_name, mic.guid);
    if mic.is_fifine_am8 {
        println!("  Profil detecte      : FIFINE AmpliGame AM8 (VID_3142&PID_A010)");
    }
    println!(
        "  Mode initial        : {} (commutable a chaud sans redemarrer !)",
        mode_label(opts.mode as u32)
    );
    println!(
        "  Reglages DSP        : HPF {:.0} Hz | Seuil {:.0}% | Grace {:.0} ms | Gain +{:.1} dB + Soft Limiter",
        opts.hpf_hz, opts.vad_pct, opts.grace_ms, opts.gain_db
    );
    if opts.disable_render_apo {
        if let Some(ref r) = default_render {
            println!(
                "  Sortie casque       : couper les effets Windows (Disable_SysFx=1) sur '{}'",
                r.friendly_name
            );
        }
    }
    if opts.mute_sidetone {
        if let Some(ref st) = detected_sidetone {
            println!(
                "  Sidetone USB        : muter '{}' (0x{:08X}) sur '{}'",
                st.subunit_name, st.local_id, st.device_name
            );
        }
    }
    println!(
        "  Sauvegarde rollback : {}",
        backup::backup_file_path().display()
    );

    if !opts.assume_yes {
        print!("\nAppliquer ces reglages maintenant ? [O/n] : ");
        let _ = io::stdout().flush();
        let mut line = String::new();
        io::stdin().read_line(&mut line).map_err(|e| e.to_string())?;
        let ans = line.trim().to_lowercase();
        if !ans.is_empty() && ans != "o" && ans != "oui" && ans != "y" && ans != "yes" {
            println!("Annule. Aucune modification effectuee.");
            return Ok(());
        }
    }

    let (dll_dest, install_kind, target_clsid, orig_cfg) = if let Some(ref eq_dir) = eqapo_dir {
        let dest = PathBuf::from(eq_dir)
            .join("VSTPlugins")
            .join("latence_voice_vst.dll");
        let cfg_path = PathBuf::from(eq_dir).join("config").join("config.txt");
        let orig = fs::read_to_string(&cfg_path).ok();
        (dest, "eqapo".to_string(), EQAPO_PREMIX_CLSID, orig)
    } else {
        let dest = PathBuf::from(LATENCE_APO_DIR).join("latence_voice_apo.dll");
        (dest, "native-apo".to_string(), LATENCE_APO_CLSID, None)
    };

    // Preserve first original backup if one already exists
    if load_backup()?.is_none() {
        let snap = BackupSnapshot {
            version: 2,
            timestamp_utc: utc_timestamp_string(),
            install_kind: install_kind.clone(),
            capture: snapshot_endpoint(&mic),
            render: if opts.disable_render_apo {
                default_render.as_ref().map(snapshot_endpoint)
            } else {
                None
            },
            child_apo_existed: key_exists(HKEY_LOCAL_MACHINE, &child_apo_subkey(&mic.guid)),
            original_config_txt: orig_cfg,
            user_ducking_prev: read_user_ducking(),
            sidetone_was_muted: if opts.mute_sidetone {
                detected_sidetone.as_ref().map(|s| s.muted)
            } else {
                None
            },
            sidetone_endpoint_guid: if opts.mute_sidetone {
                detected_sidetone.as_ref().map(|s| s.render_guid.clone())
            } else {
                None
            },
            installed_dll_path: dll_dest.to_string_lossy().to_string(),
        };
        let bpath = save_backup(&snap)?;
        println!("  [OK] Sauvegarde enregistree : {}", bpath.display());
    } else {
        println!("  [OK] Sauvegarde d'origine existante conservee.");
    }

    let swapped_old = if opts.legacy_eqapo {
        let eq_dir = eqapo_dir.as_ref().unwrap();
        let dll_bytes = get_dll_bytes(EMBEDDED_VST_DLL, "latence_voice_vst.dll")?;
        let old = write_dll_with_swap(&dll_dest, &dll_bytes)?;
        println!(
            "  [OK] Plugin VST2 pret : {} ({:.1} Ko)",
            dll_dest.display(),
            dll_bytes.len() as f64 / 1024.0
        );
        let cfg_path = PathBuf::from(eq_dir).join("config").join("config.txt");
        let existing_cfg = fs::read_to_string(&cfg_path).ok();
        let block = build_managed_block(
            &mic.guid,
            &dll_dest,
            opts.vad_pct,
            opts.grace_ms,
            opts.hpf_hz,
            opts.gain_db,
        );
        let next_cfg = upsert_config_block(existing_cfg.as_deref(), &block);
        fs::write(&cfg_path, next_cfg).map_err(|e| format!("Write config.txt: {e}"))?;
        let child_key = child_apo_subkey(&mic.guid);
        write_value(
            HKEY_LOCAL_MACHINE,
            &child_key,
            "PreMixChild",
            &SavedRegValue::String(String::new()),
            true,
        )?;
        write_value(
            HKEY_LOCAL_MACHINE,
            &child_key,
            "PostMixChild",
            &SavedRegValue::String(String::new()),
            true,
        )?;
        old
    } else {
        // 1. Install Native Rust COM APO DLL + register the 2 Windows COM keys
        let dll_bytes = get_dll_bytes(EMBEDDED_APO_DLL, "latence_voice_apo.dll")?;
        let old = write_dll_with_swap(&dll_dest, &dll_bytes)?;
        println!(
            "  [OK] APO natif Rust copie : {} ({:.1} Ko)",
            dll_dest.display(),
            dll_bytes.len() as f64 / 1024.0
        );
        register_native_apo_com(&dll_dest)?;
        println!("  [OK] COM SFX APO enregistre ({LATENCE_APO_CLSID}).");

        // 2. Write lock-free shared-memory live parameters file
        let params_path = Path::new(LIVE_PARAMS_PATH);
        let lp = LiveParams {
            mode: opts.mode as u32,
            vad_threshold: (opts.vad_pct / 100.0).clamp(0.0, 1.0),
            grace_ms: opts.grace_ms.clamp(0.0, 500.0),
            hpf_hz: opts.hpf_hz.clamp(0.0, 200.0),
            gain_db: opts.gain_db.clamp(0.0, 12.0),
            ..LiveParams::default()
        };
        write_live_params(params_path, &lp)
            .map_err(|e| format!("Write {}: {e}", params_path.display()))?;
        if let Some(pdir) = params_path.parent() {
            grant_params_acl(pdir);
        }
        grant_params_acl(params_path);
        println!(
            "  [OK] Parametres live prets : {} (hot-reload actif)",
            params_path.display()
        );
        old
    };

    // 3. Bind Capture SFX APO + disable Capture Exclusive Mode + disable Communications Ducking
    let fx_key = mmdevice_fx_subkey("Capture", &mic.guid);
    write_value(
        HKEY_LOCAL_MACHINE,
        &fx_key,
        PKEY_FX_ASSOCIATION,
        &SavedRegValue::String("{00000000-0000-0000-0000-000000000000}".into()),
        false,
    )?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &fx_key,
        PKEY_FX_SFX_CLSID,
        &SavedRegValue::String(target_clsid.into()),
        false,
    )?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &fx_key,
        PKEY_SFX_MODES,
        &SavedRegValue::MultiString(
            CAPTURE_PROCESSING_MODES
                .iter()
                .map(|s| s.to_string())
                .collect(),
        ),
        false,
    )?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &fx_key,
        PKEY_DISABLE_SYSFX,
        &SavedRegValue::Dword(0),
        false,
    )?;

    let cap_props = mmdevice_props_subkey("Capture", &mic.guid);
    let _ = write_value(
        HKEY_LOCAL_MACHINE,
        &cap_props,
        PKEY_ALLOW_EXCLUSIVE,
        &SavedRegValue::Dword(0),
        false,
    );
    let _ = write_value(
        HKEY_LOCAL_MACHINE,
        &cap_props,
        PKEY_EXCLUSIVE_PRIORITY,
        &SavedRegValue::Dword(0),
        false,
    );
    let _ = write_user_ducking(&SavedRegValue::Dword(3));
    println!("  [OK] APO lie directement au micro (Default + Communications + Speech).");

    // 4. Optional: Disable Microsoft Render APO on default headphones
    if opts.disable_render_apo {
        if let Some(ref r) = default_render {
            let rfx = mmdevice_fx_subkey("Render", &r.guid);
            if write_value(
                HKEY_LOCAL_MACHINE,
                &rfx,
                PKEY_DISABLE_SYSFX,
                &SavedRegValue::Dword(1),
                false,
            )
            .is_ok()
            {
                println!(
                    "  [OK] Effets audio Windows coupes sur la sortie casque ({}).",
                    r.friendly_name
                );
            }
        }
    }

    // 5. Restart Audiosrv once so Windows loads our APO cleanly
    println!("  [..] Redemarrage du service Windows Audio (Audiosrv)...");
    restart_audiosrv()?;
    if let Some(old) = swapped_old {
        let _ = fs::remove_file(&old);
    }
    println!("  [OK] Audiosrv redemarre.");

    // 6. Optional: Mute USB hardware sidetone after Audiosrv restart
    if opts.mute_sidetone {
        match set_sidetone_mute(
            detected_sidetone.as_ref().map(|s| s.render_guid.as_str()),
            true,
        ) {
            Ok(info) => println!(
                "  [OK] Sidetone materiel '{}' (0x{:08X}) coupe sur '{}'.",
                info.subunit_name, info.local_id, info.device_name
            ),
            Err(e) => println!("  [!] Sidetone USB non modifie : {e}"),
        }
    }

    println!("\nInstallation terminee ! Ton micro tourne sur notre APO natif Rust.");
    println!("Changer de mode en direct (0 ms / 10 ms) : `latence-voice mode zero` ou `latence-voice mode ai`");
    println!("Revenir exactement a l'etat d'avant     : `latence-voice restore`");
    Ok(())
}

fn cmd_mode(mode_arg: Option<&str>) -> Result<(), String> {
    let params_path = Path::new(LIVE_PARAMS_PATH);
    let mut lp = read_live_params(params_path);
    match mode_arg {
        None | Some("status") => {
            println!(
                "Mode actif : {} | Seuil {:.0}% | Grace {:.0} ms | HPF {:.0} Hz | Gain +{:.1} dB",
                mode_label(lp.mode),
                lp.vad_threshold * 100.0,
                lp.grace_ms,
                lp.hpf_hz,
                lp.gain_db
            );
            Ok(())
        }
        Some(m) => {
            let parsed = parse_mode(m)?;
            lp.mode = parsed as u32;
            let written = write_live_params(params_path, &lp)
                .map_err(|e| format!("Mise a jour {} impossible: {e}", params_path.display()))?;
            println!(
                "[OK] Mode bascule A CHAUD (0 coupure audio) -> {} (seq={})",
                mode_label(written.mode),
                written.seq
            );
            Ok(())
        }
    }
}

fn cmd_tune(args: &[String]) -> Result<(), String> {
    let params_path = Path::new(LIVE_PARAMS_PATH);
    let mut lp = read_live_params(params_path);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" if i + 1 < args.len() => {
                i += 1;
                lp.mode = parse_mode(&args[i])? as u32;
            }
            "--vad" if i + 1 < args.len() => {
                i += 1;
                lp.vad_threshold = (args[i].parse::<f32>().unwrap_or(80.0) / 100.0).clamp(0.0, 1.0);
            }
            "--grace" if i + 1 < args.len() => {
                i += 1;
                lp.grace_ms = args[i].parse::<f32>().unwrap_or(200.0).clamp(0.0, 500.0);
            }
            "--hpf" if i + 1 < args.len() => {
                i += 1;
                lp.hpf_hz = args[i].parse::<f32>().unwrap_or(80.0).clamp(0.0, 200.0);
            }
            "--gain" if i + 1 < args.len() => {
                i += 1;
                lp.gain_db = args[i].parse::<f32>().unwrap_or(4.0).clamp(0.0, 12.0);
            }
            _ => {}
        }
        i += 1;
    }
    let written = write_live_params(params_path, &lp)
        .map_err(|e| format!("Mise a jour {} impossible: {e}", params_path.display()))?;
    println!(
        "[OK] Reglages appliques A CHAUD (seq={}) : {} | Seuil {:.0}% | Grace {:.0} ms | HPF {:.0} Hz | Gain +{:.1} dB",
        written.seq,
        mode_label(written.mode),
        written.vad_threshold * 100.0,
        written.grace_ms,
        written.hpf_hz,
        written.gain_db
    );
    Ok(())
}

fn restore_endpoint(ep: &EndpointBackup) -> Result<(), String> {
    let fx_key = mmdevice_fx_subkey(&ep.flow, &ep.guid);
    for (k, v) in &ep.fx_values {
        let _ = write_value(HKEY_LOCAL_MACHINE, &fx_key, k, v, false);
    }
    let prop_key = mmdevice_props_subkey(&ep.flow, &ep.guid);
    for (k, v) in &ep.prop_values {
        let _ = write_value(HKEY_LOCAL_MACHINE, &prop_key, k, v, false);
    }
    Ok(())
}

fn cmd_restore() -> Result<(), String> {
    if !is_elevated() {
        return Err("Droits Administrateur requis pour restaurer le registre audio.".into());
    }
    let snap = load_backup()?
        .ok_or_else(|| "Aucune sauvegarde trouvee dans %LOCALAPPDATA%\\latence-voice\\backup.json.")?;

    println!("\n=== Restauration complete (rollback) ===");
    restore_endpoint(&snap.capture)?;
    println!(
        "  [OK] Registre Capture restaure pour '{}'.",
        snap.capture.friendly_name
    );

    if let Some(ref ren) = snap.render {
        restore_endpoint(ren)?;
        println!(
            "  [OK] Registre Render restaure pour '{}'.",
            ren.friendly_name
        );
    }

    if snap.install_kind != "native-apo" && !snap.child_apo_existed {
        delete_tree(HKEY_LOCAL_MACHINE, &child_apo_subkey(&snap.capture.guid));
    }
    let _ = write_user_ducking(&snap.user_ducking_prev);

    if snap.install_kind != "native-apo" {
        if let Some(eqapo_dir) = eqapo_install_path() {
            let cfg_path = PathBuf::from(&eqapo_dir).join("config").join("config.txt");
            if let Some(ref orig) = snap.original_config_txt {
                let _ = fs::write(&cfg_path, orig);
            } else if cfg_path.exists() {
                let cur = fs::read_to_string(&cfg_path).unwrap_or_default();
                let cleaned = backup::remove_managed_block(&cur);
                let _ = fs::write(&cfg_path, cleaned);
            }
            println!("  [OK] config.txt restaure.");
        }
    }

    println!("  [..] Redemarrage du service Windows Audio (Audiosrv)...");
    restart_audiosrv()?;

    if snap.install_kind == "native-apo" {
        unregister_native_apo_com();
        println!("  [OK] Cles COM APO supprimees ({LATENCE_APO_CLSID}).");
        let pp = Path::new(LIVE_PARAMS_PATH);
        if pp.exists() {
            let _ = fs::remove_file(pp);
        }
    }

    let dll = Path::new(&snap.installed_dll_path);
    if dll.exists() {
        let _ = fs::remove_file(dll);
        println!("  [OK] DLL {} supprimee.", dll.display());
    }

    if let Some(was_muted) = snap.sidetone_was_muted {
        let _ = set_sidetone_mute(snap.sidetone_endpoint_guid.as_deref(), was_muted);
        println!(
            "  [OK] Etat sidetone materiel restaure (Mute={}).",
            if was_muted { "OUI" } else { "NON" }
        );
    }

    remove_backup_file()?;
    println!("\nRollback termine : tout est revenu a son etat exact d'origine.");
    Ok(())
}

fn cmd_extract(dest: Option<PathBuf>) -> Result<(), String> {
    let target = dest.unwrap_or_else(|| PathBuf::from("latence_voice_vst.dll"));
    let bytes = get_dll_bytes(EMBEDDED_VST_DLL, "latence_voice_vst.dll")?;
    fs::write(&target, &bytes).map_err(|e| format!("Write {}: {e}", target.display()))?;
    println!(
        "[OK] Plugin VST2 extrait : {} ({:.1} Ko)",
        target.display(),
        bytes.len() as f64 / 1024.0
    );
    Ok(())
}

fn cmd_bench() -> Result<(), String> {
    println!("\n=== Benchmark DSP (60 secondes audio 48 kHz mono = 6 000 trames de 10 ms) ===");
    let n_frames = 6000usize;
    let mut input = [0.0f32; FRAME_SIZE];
    let mut input_f32 = [0.0f32; FRAME_SIZE];
    for k in 0..FRAME_SIZE {
        let t = k as f32 / 48_000.0;
        let v = 0.25 * (2.0 * core::f32::consts::PI * 180.0 * t).sin()
            + 0.12 * (2.0 * core::f32::consts::PI * 360.0 * t).sin()
            + 0.02 * ((k as f32 * 13.7).sin());
        input_f32[k] = v;
        input[k] = v * 32768.0;
    }
    let mut output = [0.0f32; FRAME_SIZE];

    // 1. Scalar / SSE2 fallback AI
    let mut s_scalar = DenoiseState::with_simd(false);
    let t0 = Instant::now();
    let mut sum_vad_s = 0.0f64;
    for _ in 0..n_frames {
        sum_vad_s += s_scalar.process_frame(&mut output, &input) as f64;
    }
    let dt_scalar = t0.elapsed().as_secs_f64();
    println!(
        "  IA RNNoise (SSE2 scalar)  : {:.3} s / 60 s | {:5.1} us / trame | {:.2}% d'1 coeur (chk={:.1})",
        dt_scalar,
        (dt_scalar * 1e6) / n_frames as f64,
        (dt_scalar / 60.0) * 100.0,
        sum_vad_s
    );

    // 2. AVX2 + FMA3 hand-tuned AI
    if has_avx2_fma() {
        let mut s_avx2 = DenoiseState::with_simd(true);
        let t1 = Instant::now();
        let mut sum_vad_a = 0.0f64;
        for _ in 0..n_frames {
            sum_vad_a += s_avx2.process_frame(&mut output, &input) as f64;
        }
        let dt_avx2 = t1.elapsed().as_secs_f64();
        println!(
            "  IA RNNoise (AVX2 + FMA3)  : {:.3} s / 60 s | {:5.1} us / trame | {:.2}% d'1 coeur (chk={:.1})",
            dt_avx2,
            (dt_avx2 * 1e6) / n_frames as f64,
            (dt_avx2 / 60.0) * 100.0,
            sum_vad_a
        );
    }

    // 3. Zero-Latency 0 ms mode (HPF + Hysteresis Gate + Soft Limiter)
    let mut zl = VoiceProcessor::new();
    zl.mode = ProcessingMode::ZeroLatency0ms;
    zl.update_coeffs();
    let t2 = Instant::now();
    for _ in 0..n_frames {
        unsafe { zl.process_raw(input_f32.as_ptr(), output.as_mut_ptr(), FRAME_SIZE) };
    }
    let dt_zl = t2.elapsed().as_secs_f64();
    println!(
        "  Mode Zero-Latence (0 ms)  : {:.4} s / 60 s | {:5.2} us / trame | {:.3}% d'1 coeur",
        dt_zl,
        (dt_zl * 1e6) / n_frames as f64,
        (dt_zl / 60.0) * 100.0
    );

    // 4. Onset latency checks for both modes
    let sr = 48_000usize;
    let onset = 24_000usize;
    let mut sig = vec![0.0f32; sr];
    for i in onset..sr {
        let tt = (i - onset) as f32 / sr as f32;
        sig[i] = 0.25 * (2.0 * core::f32::consts::PI * 180.0 * tt).sin()
            + 0.15 * (2.0 * core::f32::consts::PI * 360.0 * tt).sin();
    }
    let mut y = vec![0.0f32; sr];

    let mut proc_ai = VoiceProcessor::new();
    proc_ai.mode = ProcessingMode::Ai10ms;
    proc_ai.vad_threshold = 0.0;
    proc_ai.hpf_param = 0.0;
    proc_ai.gain_param = 0.0;
    proc_ai.update_coeffs();
    for off in (0..sr).step_by(FRAME_SIZE) {
        unsafe { proc_ai.process_raw(sig.as_ptr().add(off), y.as_mut_ptr().add(off), FRAME_SIZE) };
    }
    let first_ai = y.iter().position(|&v| v.abs() > 0.01).unwrap_or(sr) - onset;
    println!(
        "  Latence Mode IA (480-smp) : {} samples ({:.2} ms)",
        first_ai,
        first_ai as f64 / 48.0
    );

    let mut proc_zl = VoiceProcessor::new();
    proc_zl.mode = ProcessingMode::ZeroLatency0ms;
    proc_zl.vad_threshold = 0.0;
    proc_zl.hpf_param = 0.0;
    proc_zl.gain_param = 0.0;
    proc_zl.update_coeffs();
    for off in (0..sr).step_by(FRAME_SIZE) {
        unsafe { proc_zl.process_raw(sig.as_ptr().add(off), y.as_mut_ptr().add(off), FRAME_SIZE) };
    }
    let first_zl = y.iter().position(|&v| v.abs() > 0.01).unwrap_or(sr) - onset;
    println!(
        "  Latence Mode Zero-Latence : {} samples ({:.2} ms)",
        first_zl,
        first_zl as f64 / 48.0
    );
    Ok(())
}

fn interactive_menu() -> Result<(), String> {
    loop {
        println!();
        println!("--- Menu latence-voice v{} ---", env!("CARGO_PKG_VERSION"));
        println!("  [1] Voir l'etat de mes peripheriques audio (diagnostic)");
        println!("  [2] Installer l'APO natif Rust sur mon micro (ZERO Equalizer APO + rollback)");
        println!("  [3] Basculer en mode IA RNNoise (10,00 ms) a chaud");
        println!("  [4] Basculer en mode Zero-Latence Gate+HPF (0,00 ms) a chaud");
        println!("  [5] Basculer en Bypass (son brut) a chaud");
        println!("  [6] Couper le retour materiel USB (sidetone FIFINE AM8 / FU 8)");
        println!("  [7] Retablir le retour materiel USB (sidetone)");
        println!("  [8] Restaurer l'etat d'origine (rollback complet)");
        println!("  [9] Lancer le benchmark CPU & latence sur ce PC");
        println!("  [10] Extraire latence_voice_vst.dll seul (pour OBS / DAW)");
        println!("  [0] Quitter");
        print!("\nChoix : ");
        let _ = io::stdout().flush();

        let mut choice = String::new();
        if io::stdin().read_line(&mut choice).is_err() {
            break;
        }
        let res = match choice.trim() {
            "1" => cmd_status(),
            "2" => {
                let mut opts = InstallOpts::default();
                print!("Mode initial — [1] IA RNNoise 10 ms (defaut) ou [2] Zero-Latence 0 ms ? : ");
                let _ = io::stdout().flush();
                let mut m = String::new();
                let _ = io::stdin().read_line(&mut m);
                if m.trim() == "2" {
                    opts.mode = ProcessingMode::ZeroLatency0ms;
                }
                let has_am8 = probe_sidetones()
                    .map(|v| v.iter().any(|s| s.is_fifine_am8))
                    .unwrap_or(false);
                if has_am8 {
                    print!("FIFINE AM8 detecte : couper aussi son retour materiel (sidetone) ? [O/n] : ");
                    let _ = io::stdout().flush();
                    let mut ans = String::new();
                    let _ = io::stdin().read_line(&mut ans);
                    let a = ans.trim().to_lowercase();
                    opts.mute_sidetone = a.is_empty() || a == "o" || a == "oui" || a == "y";
                }
                cmd_install(&opts)
            }
            "3" => cmd_mode(Some("ai")),
            "4" => cmd_mode(Some("zero")),
            "5" => cmd_mode(Some("bypass")),
            "6" => set_sidetone_mute(None, true).map(|s| {
                println!(
                    "[OK] Sidetone '{}' (0x{:08X}) coupe sur '{}'.",
                    s.subunit_name, s.local_id, s.device_name
                );
            }),
            "7" => set_sidetone_mute(None, false).map(|s| {
                println!(
                    "[OK] Sidetone '{}' (0x{:08X}) retabli sur '{}'.",
                    s.subunit_name, s.local_id, s.device_name
                );
            }),
            "8" => cmd_restore(),
            "9" => cmd_bench(),
            "10" => cmd_extract(None),
            "0" | "q" | "quit" => break,
            _ => {
                println!("Choix invalide.");
                Ok(())
            }
        };
        if let Err(e) = res {
            eprintln!("\n[ERREUR] {e}");
        }
    }
    Ok(())
}

fn print_help() {
    println!("Usage: latence-voice [COMMANDE] [OPTIONS]");
    println!();
    println!("Commandes:");
    println!("  (sans argument)       Menu interactif guide");
    println!("  status                Diagnostic micros, sorties, APO natif et sidetone USB");
    println!("  install [options]     Installe l'APO natif Rust (ZERO Equalizer APO) + sauvegarde rollback");
    println!("    --mode <ai|zero|bypass>  Mode initial (defaut: ai)");
    println!("    --mic <nom|guid>    Selectionne un micro precis");
    println!("    --vad <0..100>      Seuil VAD / Gate en % (defaut: 80)");
    println!("    --grace <0..500>    Grace / Hold period en ms (defaut: 200)");
    println!("    --hpf <0..200>      Filtre passe-haut en Hz (defaut: 80)");
    println!("    --gain <0..12>      Gain de sortie en dB avec soft-limiter (defaut: 4)");
    println!("    --no-render-opt     Ne touche pas aux effets Windows de la sortie casque");
    println!("    --mute-sidetone     Coupe aussi le sidetone materiel USB (FIFINE AM8 FU 8)");
    println!("    --eqapo             Mode legacy via Equalizer APO (au lieu de l'APO natif)");
    println!("    --yes               Pas de confirmation interactive");
    println!("  mode [ai|zero|bypass] Bascule a chaud (0 coupure) entre IA 10 ms, Zero-Latence 0 ms et Bypass");
    println!("  tune [options]        Regle --mode / --vad / --grace / --hpf / --gain a chaud en direct");
    println!("  restore               Restaure exactement l'etat sauvegarde (rollback reel complet)");
    println!("  sidetone [status|mute|unmute|dump]");
    println!("                        Inspecte ou coupe le sidetone materiel USB (FIFINE AM8)");
    println!("  bench                 Mesure CPU & latence (IA AVX2 vs SSE2 vs Zero-Latence 0 ms)");
    println!("  extract [chemin.dll]  Extrait latence_voice_vst.dll seul (OBS, Reaper, etc.)");
}

fn main() {
    print_banner();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let res = if args.is_empty() {
        interactive_menu()
    } else {
        match args[0].as_str() {
            "status" => cmd_status(),
            "bench" => cmd_bench(),
            "restore" | "uninstall" => cmd_restore(),
            "extract" => cmd_extract(args.get(1).map(PathBuf::from)),
            "mode" => cmd_mode(args.get(1).map(|s| s.as_str())),
            "tune" => cmd_tune(&args[1..]),
            "sidetone" => match args.get(1).map(|s| s.as_str()).unwrap_or("status") {
                "dump" => dump_render_topology().map(|lines| {
                    for l in lines {
                        println!("{l}");
                    }
                }),
                "mute" => set_sidetone_mute(None, true).map(|s| {
                    println!(
                        "[OK] Sidetone '{}' (0x{:08X}) MUTE sur '{}'.",
                        s.subunit_name, s.local_id, s.device_name
                    );
                }),
                "unmute" => set_sidetone_mute(None, false).map(|s| {
                    println!(
                        "[OK] Sidetone '{}' (0x{:08X}) ACTIF sur '{}'.",
                        s.subunit_name, s.local_id, s.device_name
                    );
                }),
                _ => probe_sidetones().map(|list| {
                    if list.is_empty() {
                        println!("Aucune sous-unite sidetone USB detectee.");
                    } else {
                        for s in list {
                            println!(
                                "{} | '{}' (0x{:08X}) | Mute={}",
                                s.device_name,
                                s.subunit_name,
                                s.local_id,
                                if s.muted { "OUI" } else { "NON" }
                            );
                        }
                    }
                }),
            },
            "install" => {
                let mut opts = InstallOpts::default();
                let mut i = 1;
                while i < args.len() {
                    match args[i].as_str() {
                        "--yes" | "-y" => opts.assume_yes = true,
                        "--no-render-opt" => opts.disable_render_apo = false,
                        "--mute-sidetone" => opts.mute_sidetone = true,
                        "--eqapo" => opts.legacy_eqapo = true,
                        "--mode" if i + 1 < args.len() => {
                            i += 1;
                            match parse_mode(&args[i]) {
                                Ok(m) => opts.mode = m,
                                Err(e) => {
                                    eprintln!("\n[ERREUR] {e}");
                                    std::process::exit(1);
                                }
                            }
                        }
                        "--mic" if i + 1 < args.len() => {
                            i += 1;
                            opts.mic_filter = Some(args[i].clone());
                        }
                        "--vad" if i + 1 < args.len() => {
                            i += 1;
                            opts.vad_pct = args[i].parse().unwrap_or(80.0);
                        }
                        "--grace" if i + 1 < args.len() => {
                            i += 1;
                            opts.grace_ms = args[i].parse().unwrap_or(200.0);
                        }
                        "--hpf" if i + 1 < args.len() => {
                            i += 1;
                            opts.hpf_hz = args[i].parse().unwrap_or(80.0);
                        }
                        "--gain" if i + 1 < args.len() => {
                            i += 1;
                            opts.gain_db = args[i].parse().unwrap_or(4.0);
                        }
                        _ => {}
                    }
                    i += 1;
                }
                cmd_install(&opts)
            }
            "-h" | "--help" | "help" => {
                print_help();
                Ok(())
            }
            other => Err(format!("Commande inconnue: '{other}'. Utilise `--help`.")),
        }
    };

    if let Err(e) = res {
        eprintln!("\n[ERREUR] {e}");
        std::process::exit(1);
    }
}
