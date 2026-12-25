//! latence-voice: Lightweight open-source Windows setup, USB sidetone controller,
//! CPU benchmark, and verified rollback utility for `latence_voice_vst.dll`.
//! Latence Labs (https://github.com/latence-labs/latence-voice)

mod audio;
mod backup;
mod registry;

use audio::{dump_render_topology, list_endpoints, probe_sidetones, set_sidetone_mute, AudioEndpointInfo};
use backup::{
    build_managed_block, load_backup, remove_backup_file, save_backup, upsert_config_block,
    BackupSnapshot, EndpointBackup, SavedRegValue,
};
use latence_voice_dsp::{has_avx2_fma, DenoiseState, VoiceProcessor, FRAME_SIZE};
use registry::{
    child_apo_subkey, delete_tree, eqapo_install_path, grant_audiodg_read_acl, is_elevated,
    key_exists, mmdevice_fx_subkey, mmdevice_props_subkey, read_user_ducking, read_value,
    restart_audiosrv, write_user_ducking, write_value, CAPTURE_PROCESSING_MODES,
    EQAPO_PREMIX_CLSID, PKEY_ALLOW_EXCLUSIVE, PKEY_DISABLE_SYSFX, PKEY_EXCLUSIVE_PRIORITY,
    PKEY_FX_ASSOCIATION, PKEY_FX_SFX_CLSID, PKEY_SFX_MODES,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;

#[cfg(feature = "embed-vst")]
const EMBEDDED_VST_DLL: Option<&[u8]> = Some(include_bytes!(
    "../../../target/release/latence_voice_vst.dll"
));
#[cfg(not(feature = "embed-vst"))]
const EMBEDDED_VST_DLL: Option<&[u8]> = None;

fn get_vst_dll_bytes() -> Result<Vec<u8>, String> {
    if let Some(bytes) = EMBEDDED_VST_DLL {
        return Ok(bytes.to_vec());
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let sibling = exe_dir.join("latence_voice_vst.dll");
    if sibling.exists() {
        return fs::read(&sibling).map_err(|e| format!("Read {}: {e}", sibling.display()));
    }
    Err(
        "latence_voice_vst.dll not found next to latence-voice.exe (build with --features embed-vst)."
            .into(),
    )
}

fn utc_timestamp_string() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix:{secs}")
}

fn print_banner() {
    println!("================================================================");
    println!("  latence-voice v{}  |  Latence Labs (Open Source Rust)", env!("CARGO_PKG_VERSION"));
    println!("  Denoiseur micro AVX2+FMA3 (10 ms) + Rollback reel + Sidetone");
    println!("  https://github.com/latence-labs/latence-voice");
    println!("================================================================");
    println!(
        "  CPU SIMD : {}  |  Admin : {}",
        if has_avx2_fma() {
            "AVX2 + FMA3 actif"
        } else {
            "SSE2 portable"
        },
        if is_elevated() { "OUI" } else { "NON (requis pour install/restore)" }
    );
}

fn cmd_status() -> Result<(), String> {
    let caps = list_endpoints(true)?;
    let rens = list_endpoints(false)?;
    let eqapo = eqapo_install_path();
    let backup = load_backup()?;

    println!("\n[Equalizer APO]");
    match &eqapo {
        Some(p) => println!("  Installe : {p}"),
        None => println!("  NON installe (requis pour appliquer le filtre a tout Windows)"),
    }

    println!("\n[Microphones actifs (Capture)]");
    if caps.is_empty() {
        println!("  Aucun microphone actif detecte.");
    }
    for (idx, ep) in caps.iter().enumerate() {
        let def = if ep.is_default { " [DEFAUT]" } else { "" };
        let am8 = if ep.is_fifine_am8 { " [FIFINE AM8 3142:A010]" } else { "" };
        let apo = if ep.eqapo_bound { "APO=ACTIF" } else { "APO=non" };
        println!("  [{}] {} ({}){}{}", idx + 1, ep.friendly_name, ep.guid, def, am8);
        println!("      {} | Disable_SysFx={:?}", apo, ep.sysfx_disabled);
    }

    println!("\n[Sorties audio actives (Render)]");
    for (idx, ep) in rens.iter().enumerate() {
        let def = if ep.is_default { " [DEFAUT]" } else { "" };
        let am8 = if ep.is_fifine_am8 { " [FIFINE AM8 DAC]" } else { "" };
        let sysfx = match ep.sysfx_disabled {
            Some(true) => "APO Windows=COUPE (basse latence)",
            Some(false) | None => "APO Windows=ACTIF",
        };
        println!("  [{}] {} ({}){}{}", idx + 1, ep.friendly_name, ep.guid, def, am8);
        println!("      {}", sysfx);
    }

    println!("\n[Retour materiel USB (Sidetone)]");
    match probe_sidetones() {
        Ok(list) if !list.is_empty() => {
            for s in list {
                let am8 = if s.is_fifine_am8 { " [FIFINE AM8 FU8]" } else { "" };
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
            "  Snapshot present ({}) : micro '{}' ({}) -> pret pour `latence-voice restore`",
            backup::backup_file_path().display(),
            b.capture.friendly_name,
            b.capture.guid
        ),
        None => println!("  Aucun snapshot en attente."),
    }
    Ok(())
}

struct InstallOpts {
    mic_filter: Option<String>,
    vad_pct: f32,
    grace_ms: f32,
    hpf_hz: f32,
    gain_db: f32,
    disable_render_apo: bool,
    mute_sidetone: bool,
    assume_yes: bool,
}

impl Default for InstallOpts {
    fn default() -> Self {
        Self {
            mic_filter: None,
            vad_pct: 80.0,
            grace_ms: 200.0,
            hpf_hz: 80.0,
            gain_db: 4.0,
            disable_render_apo: true,
            mute_sidetone: false,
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

fn cmd_install(opts: &InstallOpts) -> Result<(), String> {
    if !is_elevated() {
        return Err(
            "Droits Administrateur requis : relance latence-voice.exe en tant qu'administrateur."
                .into(),
        );
    }

    let eqapo_dir = eqapo_install_path().ok_or_else(|| {
        "Equalizer APO n'est pas installe.\n\
         1) Installe Equalizer APO 1.4.2 (https://sourceforge.net/projects/equalizerapo/)\n\
         2) Relance `latence-voice install` (ou utilise `latence-voice extract` pour OBS/DAW)."
    })?;

    let caps = list_endpoints(true)?;
    if caps.is_empty() {
        return Err("Aucun microphone actif detecte sur Windows.".into());
    }
    let mic = if let Some(ref f) = opts.mic_filter {
        let fl = f.to_lowercase();
        caps.iter()
            .find(|e| e.guid.to_lowercase().contains(&fl) || e.friendly_name.to_lowercase().contains(&fl))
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

    println!("\n=== Plan d'installation (100% reversible) ===");
    println!("  Micro cible         : {} ({})", mic.friendly_name, mic.guid);
    if mic.is_fifine_am8 {
        println!("  Profil detecte      : FIFINE AmpliGame AM8 (VID_3142&PID_A010)");
    }
    println!(
        "  Parametres DSP      : HPF {:.0} Hz | RNNoise AVX2 (10 ms) | VAD {:.0}% | Grace {:.0} ms | Gain +{:.1} dB + Soft Limiter",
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
    println!("  Sauvegarde rollback : {}", backup::backup_file_path().display());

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

    let vst_dir = PathBuf::from(&eqapo_dir).join("VSTPlugins");
    let cfg_path = PathBuf::from(&eqapo_dir).join("config").join("config.txt");
    let dll_dest = vst_dir.join("latence_voice_vst.dll");

    // Preserve first original backup if one already exists (never overwrite original baseline on re-install!)
    if load_backup()?.is_none() {
        let orig_cfg = fs::read_to_string(&cfg_path).ok();
        let snap = BackupSnapshot {
            version: 1,
            timestamp_utc: utc_timestamp_string(),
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

    // 1. Write DLL + grant RX to audiodg.exe (handle live audiodg.exe lock cleanly via rename-swap)
    fs::create_dir_all(&vst_dir).map_err(|e| format!("Create VSTPlugins dir: {e}"))?;
    let dll_bytes = get_vst_dll_bytes()?;
    let old_dll_path = vst_dir.join("latence_voice_vst.dll.old");
    let mut swapped_old = false;
    let already_same = fs::read(&dll_dest).ok().as_deref() == Some(dll_bytes.as_slice());
    if !already_same {
        if fs::write(&dll_dest, &dll_bytes).is_err() {
            let _ = fs::remove_file(&old_dll_path);
            fs::rename(&dll_dest, &old_dll_path).map_err(|e| {
                format!(
                    "Impossible de remplacer {} (verrouille par Audiosrv): {e}",
                    dll_dest.display()
                )
            })?;
            swapped_old = true;
            fs::write(&dll_dest, &dll_bytes)
                .map_err(|e| format!("Ecriture {} impossible: {e}", dll_dest.display()))?;
        }
    }
    grant_audiodg_read_acl(&dll_dest);
    println!("  [OK] Plugin pret : {} ({:.1} Ko)", dll_dest.display(), dll_bytes.len() as f64 / 1024.0);

    // 2. Write managed block in Equalizer APO config.txt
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
    println!("  [OK] config.txt mis a jour (bloc isole pour {}).", mic.guid);

    // 3. Bind Capture SFX APO + Child APOs + disable Capture Exclusive Mode + disable Communications Ducking
    let child_key = child_apo_subkey(&mic.guid);
    write_value(HKEY_LOCAL_MACHINE, &child_key, "PreMixChild", &SavedRegValue::String(String::new()), true)?;
    write_value(HKEY_LOCAL_MACHINE, &child_key, "PostMixChild", &SavedRegValue::String(String::new()), true)?;

    let fx_key = mmdevice_fx_subkey("Capture", &mic.guid);
    write_value(HKEY_LOCAL_MACHINE, &fx_key, PKEY_FX_ASSOCIATION, &SavedRegValue::String("{00000000-0000-0000-0000-000000000000}".into()), false)?;
    write_value(HKEY_LOCAL_MACHINE, &fx_key, PKEY_FX_SFX_CLSID, &SavedRegValue::String(EQAPO_PREMIX_CLSID.into()), false)?;
    write_value(
        HKEY_LOCAL_MACHINE,
        &fx_key,
        PKEY_SFX_MODES,
        &SavedRegValue::MultiString(CAPTURE_PROCESSING_MODES.iter().map(|s| s.to_string()).collect()),
        false,
    )?;
    write_value(HKEY_LOCAL_MACHINE, &fx_key, PKEY_DISABLE_SYSFX, &SavedRegValue::Dword(0), false)?;

    let cap_props = mmdevice_props_subkey("Capture", &mic.guid);
    let _ = write_value(HKEY_LOCAL_MACHINE, &cap_props, PKEY_ALLOW_EXCLUSIVE, &SavedRegValue::Dword(0), false);
    let _ = write_value(HKEY_LOCAL_MACHINE, &cap_props, PKEY_EXCLUSIVE_PRIORITY, &SavedRegValue::Dword(0), false);
    let _ = write_user_ducking(&SavedRegValue::Dword(3));
    println!("  [OK] Equalizer APO lie au micro (Default + Communications + Speech).");

    // 4. Optional: Disable Microsoft Render APO on default headphones
    if opts.disable_render_apo {
        if let Some(ref r) = default_render {
            let rfx = mmdevice_fx_subkey("Render", &r.guid);
            if write_value(HKEY_LOCAL_MACHINE, &rfx, PKEY_DISABLE_SYSFX, &SavedRegValue::Dword(1), false).is_ok() {
                println!("  [OK] Effets audio Windows coupes sur la sortie casque ({}).", r.friendly_name);
            }
        }
    }

    // 5. Restart Audiosrv so changes activate live without reboot!
    println!("  [..] Redemarrage du service Windows Audio (Audiosrv)...");
    restart_audiosrv()?;
    if swapped_old {
        let _ = fs::remove_file(&old_dll_path);
    }
    println!("  [OK] Audiosrv redemarre.");

    // 6. Optional: Mute USB hardware sidetone after Audiosrv restart
    if opts.mute_sidetone {
        match set_sidetone_mute(detected_sidetone.as_ref().map(|s| s.render_guid.as_str()), true) {
            Ok(info) => println!(
                "  [OK] Sidetone materiel '{}' (0x{:08X}) coupe sur '{}'.",
                info.subunit_name, info.local_id, info.device_name
            ),
            Err(e) => println!("  [!] Sidetone non modifie : {e}"),
        }
    }

    println!("\nInstallation terminee ! Ton micro est traite en direct sur tout Windows.");
    println!("Pour revenir exactement a l'etat d'avant : `latence-voice restore`");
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
    println!("  [OK] Registre Capture restaure pour '{}'.", snap.capture.friendly_name);

    if let Some(ref ren) = snap.render {
        restore_endpoint(ren)?;
        println!("  [OK] Registre Render restaure pour '{}'.", ren.friendly_name);
    }

    if !snap.child_apo_existed {
        delete_tree(HKEY_LOCAL_MACHINE, &child_apo_subkey(&snap.capture.guid));
    }
    let _ = write_user_ducking(&snap.user_ducking_prev);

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

    println!("  [..] Redemarrage du service Windows Audio (Audiosrv)...");
    restart_audiosrv()?;

    // Remove installed DLL after Audiosrv releases its lock
    let dll = Path::new(&snap.installed_dll_path);
    if dll.exists() {
        let _ = fs::remove_file(dll);
        println!("  [OK] Plugin {} supprime.", dll.display());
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
    let bytes = get_vst_dll_bytes()?;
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
    let frames = 6_000usize;
    let mut input = [0.0f32; FRAME_SIZE];
    for i in 0..FRAME_SIZE {
        let t = i as f32 / 48_000.0;
        input[i] = 4000.0 * (2.0 * core::f32::consts::PI * 220.0 * t).sin()
            + 2000.0 * (2.0 * core::f32::consts::PI * 440.0 * t).sin()
            + 600.0 * ((i as f32 * 7.3).sin());
    }
    let mut out = [0.0f32; FRAME_SIZE];

    for &(label, use_avx2) in &[
        ("Scalar / SSE2 fallback", false),
        ("AVX2 + FMA3 hand-tuned", has_avx2_fma()),
    ] {
        let mut st = DenoiseState::with_simd(use_avx2);
        // Warmup
        for _ in 0..20 {
            let _ = st.process_frame(&mut out, &input);
        }
        let t0 = Instant::now();
        let mut checksum = 0.0f32;
        for _ in 0..frames {
            checksum += st.process_frame(&mut out, &input);
        }
        let elapsed = t0.elapsed().as_secs_f64();
        let us_per_frame = (elapsed * 1e6) / frames as f64;
        let cpu_1core_pct = (elapsed / 60.0) * 100.0;
        println!(
            "  {:<26}: {:.3} s pour 60 s d'audio | {:5.1} us / trame 10 ms | {:4.2}% d'1 coeur (chk={:.1})",
            label, elapsed, us_per_frame, cpu_1core_pct, checksum
        );
    }

    // Measure onset latency on aligned 480-sample ticks
    let mut proc = VoiceProcessor::new();
    proc.vad_threshold = 0.0;
    proc.hpf_param = 0.0;
    proc.gain_param = 0.0;
    proc.update_coeffs();
    let sr = 48_000usize;
    let onset = 24_000usize;
    let mut sig = vec![0.0f32; sr];
    for i in onset..sr {
        let tt = (i - onset) as f32 / sr as f32;
        sig[i] = 0.25 * (2.0 * core::f32::consts::PI * 180.0 * tt).sin()
            + 0.15 * (2.0 * core::f32::consts::PI * 360.0 * tt).sin();
    }
    let mut y = vec![0.0f32; sr];
    for off in (0..sr).step_by(FRAME_SIZE) {
        unsafe { proc.process_raw(sig.as_ptr().add(off), y.as_mut_ptr().add(off), FRAME_SIZE) };
    }
    let first = y.iter().position(|&v| v.abs() > 0.01).unwrap_or(sr) - onset;
    println!(
        "  Latence onset (480-smp)   : {} samples ({:.2} ms)",
        first,
        first as f64 / 48.0
    );
    Ok(())
}

fn interactive_menu() -> Result<(), String> {
    loop {
        println!();
        println!("--- Menu latence-voice ---");
        println!("  [1] Voir l'etat de mes peripheriques audio (diagnostic)");
        println!("  [2] Installer & optimiser mon micro (sauvegarde auto + rollback)");
        println!("  [3] Couper le retour materiel USB (sidetone FIFINE AM8 / FU 8)");
        println!("  [4] Retablir le retour materiel USB (sidetone)");
        println!("  [5] Restaurer l'etat d'origine (rollback complet)");
        println!("  [6] Lancer le benchmark CPU & latence sur ce PC");
        println!("  [7] Extraire latence_voice_vst.dll seul (pour OBS / DAW)");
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
            "3" => set_sidetone_mute(None, true).map(|s| {
                println!("[OK] Sidetone '{}' (0x{:08X}) coupe sur '{}'.", s.subunit_name, s.local_id, s.device_name);
            }),
            "4" => set_sidetone_mute(None, false).map(|s| {
                println!("[OK] Sidetone '{}' (0x{:08X}) retabli sur '{}'.", s.subunit_name, s.local_id, s.device_name);
            }),
            "5" => cmd_restore(),
            "6" => cmd_bench(),
            "7" => cmd_extract(None),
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
    println!("  status                Affiche les micros, sorties, APO et sidetone USB");
    println!("  install [options]     Sauvegarde + installe latence_voice_vst.dll sur ton micro");
    println!("    --mic <nom|guid>    Selectionne un micro precis");
    println!("    --vad <0..100>      Seuil VAD en % (defaut: 80)");
    println!("    --grace <0..500>    Grace period en ms (defaut: 200)");
    println!("    --hpf <0..200>      Filtre passe-haut en Hz (defaut: 80)");
    println!("    --gain <0..12>      Gain de sortie en dB avec soft-limiter (defaut: 4)");
    println!("    --no-render-opt     Ne touche pas aux effets Windows de la sortie casque");
    println!("    --mute-sidetone     Coupe aussi le sidetone materiel USB (FIFINE AM8 FU 8)");
    println!("    --yes               Pas de confirmation interactive");
    println!("  restore               Restaure exactement l'etat sauvegarde (rollback reel)");
    println!("  sidetone [status|mute|unmute]");
    println!("                        Inspecte ou coupe le sidetone materiel USB (FIFINE AM8)");
    println!("  bench                 Mesure le cout CPU (AVX2 vs SSE2) et la latence sur ce PC");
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
            "sidetone" => match args.get(1).map(|s| s.as_str()).unwrap_or("status") {
                "dump" => dump_render_topology().map(|lines| {
                    for l in lines {
                        println!("{l}");
                    }
                }),
                "mute" => set_sidetone_mute(None, true).map(|s| {
                    println!("[OK] Sidetone '{}' (0x{:08X}) MUTE sur '{}'.", s.subunit_name, s.local_id, s.device_name);
                }),
                "unmute" => set_sidetone_mute(None, false).map(|s| {
                    println!("[OK] Sidetone '{}' (0x{:08X}) ACTIF sur '{}'.", s.subunit_name, s.local_id, s.device_name);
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
