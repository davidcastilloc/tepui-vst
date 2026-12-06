//! Offline-first OTA & local JSON preset catalog loader with unified physical units (Hz/seconds).
//!
//! Allows updating curated TEPUI preset packs or editing `%APPDATA%/Tepui/Presets/custom_bank.json`
//! without recompiling the VST3 binary:
//! 1. Embedded fallback (`presets/catalog.v1.json`) guarantees instant 0 ms offline boot.
//! 2. Local OTA cache (`%APPDATA%/Tepui/Presets/catalog_cache.json`) overrides when newer.
//! 3. Local producer overrides (`%APPDATA%/Tepui/Presets/custom_bank.json`) hot-reload at top priority.
//! 4. Silent background sync uses `ETag` / `If-None-Match` and atomic `.tmp` -> `rename` writes.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

/// Current supported JSON schema version for external preset catalogs.
pub const PRESET_CATALOG_SCHEMA_VERSION: u32 = 1;

/// Maximum accepted remote/local catalog file size (2 MiB safety guard).
pub const MAX_PRESET_CATALOG_BYTES: usize = 2 * 1024 * 1024;

/// Default remote OTA catalog URL (overrideable via `TEPUI_PRESET_CATALOG_URL`).
pub const DEFAULT_REMOTE_PRESET_CATALOG_URL: &str =
    "https://raw.githubusercontent.com/davidcastilloc/tepui-vst/main/presets/catalog.v1.json";

/// Embedded fallback catalog bundled from the repository root (`presets/catalog.v1.json`).
pub const EMBEDDED_PRESET_CATALOG_JSON: &str =
    include_str!("../../../presets/catalog.v1.json");

static BACKGROUND_SYNC_STARTED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalPackInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub icon: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModRouteSpec {
    pub source: String,
    pub target: String,
}

/// Unified physical-unit synth patch parameters (seconds, Hz, real mode indices).
/// Missing fields default cleanly to musically safe values so partial JSON patches never glitch.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PhysicalPatchParams {
    pub attack_s: f32,
    pub decay_s: f32,
    pub sustain: f32,
    pub release_s: f32,
    pub cutoff_hz: f32,
    pub resonance: f32,
    pub filter_mode: i32,
    pub space_mix: f32,
    pub lfo_rate_hz: f32,
    pub lfo_depth: f32,
    pub lfo_target: i32,
    pub lfo_shape: i32,
    pub wt_pos: f32,
    pub wt_warp: f32,
    pub wt_warp_mode: u8,
    pub unison_voices: u8,
    pub unison_detune: f32,
    pub sub_level: f32,
    pub osc_b_level: f32,
    pub fm_from_b: f32,
    pub drive: f32,
    pub ott: f32,
    pub env2_target: u8,
    pub env2_depth: f32,
    pub env_curve: f32,
    pub glide_mode: u8,
    pub granular_mode: u8,
    pub fx_mode: u8,
    pub chord_mode: u8,
    pub tuning_mode: u8,
    pub arp_mode: i32,
    pub root_note: i32,
    pub macro1: f32,
    pub macro2: f32,
    pub macro3: f32,
    pub macro4: f32,
}

impl Default for PhysicalPatchParams {
    fn default() -> Self {
        Self {
            attack_s: 0.005,
            decay_s: 0.45,
            sustain: 0.40,
            release_s: 0.45,
            cutoff_hz: 6500.0,
            resonance: 0.90,
            filter_mode: 0,
            space_mix: 0.22,
            lfo_rate_hz: 2.5,
            lfo_depth: 0.0,
            lfo_target: 0,
            lfo_shape: 0,
            wt_pos: 0.0,
            wt_warp: 0.0,
            wt_warp_mode: 0,
            unison_voices: 1,
            unison_detune: 0.0,
            sub_level: 0.0,
            osc_b_level: 0.0,
            fm_from_b: 0.0,
            drive: 0.05,
            ott: 0.10,
            env2_target: 0,
            env2_depth: 0.0,
            env_curve: 0.0,
            glide_mode: 0,
            granular_mode: 0,
            fx_mode: 0,
            chord_mode: 0,
            tuning_mode: 0,
            arp_mode: 0,
            root_note: 60,
            macro1: 0.0,
            macro2: 0.0,
            macro3: 0.0,
            macro4: 0.0,
        }
    }
}

impl PhysicalPatchParams {
    /// Clamps every parameter to safe physical DSP bounds and replaces non-finite values with defaults.
    pub fn sanitized(&self) -> Self {
        let d = Self::default();
        let fin = |v: f32, fb: f32, lo: f32, hi: f32| {
            if v.is_finite() {
                v.clamp(lo, hi)
            } else {
                fb
            }
        };
        Self {
            attack_s: fin(self.attack_s, d.attack_s, 0.001, 5.0),
            decay_s: fin(self.decay_s, d.decay_s, 0.001, 5.0),
            sustain: fin(self.sustain, d.sustain, 0.0, 1.0),
            release_s: fin(self.release_s, d.release_s, 0.001, 10.0),
            cutoff_hz: fin(self.cutoff_hz, d.cutoff_hz, 20.0, 20000.0),
            resonance: fin(self.resonance, d.resonance, 0.1, 10.0),
            filter_mode: self.filter_mode.clamp(0, 8),
            space_mix: fin(self.space_mix, d.space_mix, 0.0, 1.0),
            lfo_rate_hz: fin(self.lfo_rate_hz, d.lfo_rate_hz, 0.1, 20.0),
            lfo_depth: fin(self.lfo_depth, d.lfo_depth, 0.0, 1.0),
            lfo_target: self.lfo_target.clamp(0, 3),
            lfo_shape: self.lfo_shape.clamp(0, 5),
            wt_pos: fin(self.wt_pos, d.wt_pos, 0.0, 1.0),
            wt_warp: fin(self.wt_warp, d.wt_warp, 0.0, 1.0),
            wt_warp_mode: self.wt_warp_mode.min(3),
            unison_voices: self.unison_voices.clamp(1, 8),
            unison_detune: fin(self.unison_detune, d.unison_detune, 0.0, 1.0),
            sub_level: fin(self.sub_level, d.sub_level, 0.0, 1.0),
            osc_b_level: fin(self.osc_b_level, d.osc_b_level, 0.0, 1.0),
            fm_from_b: fin(self.fm_from_b, d.fm_from_b, 0.0, 1.0),
            drive: fin(self.drive, d.drive, 0.0, 1.0),
            ott: fin(self.ott, d.ott, 0.0, 1.0),
            env2_target: self.env2_target.min(2),
            env2_depth: fin(self.env2_depth, d.env2_depth, -1.0, 1.0),
            env_curve: fin(self.env_curve, d.env_curve, -1.0, 1.0),
            glide_mode: self.glide_mode.min(2),
            granular_mode: self.granular_mode.min(2),
            fx_mode: self.fx_mode.min(3),
            chord_mode: self.chord_mode.min(5),
            tuning_mode: self.tuning_mode.min(3),
            arp_mode: self.arp_mode.clamp(0, 4),
            root_note: self.root_note.clamp(0, 127),
            macro1: fin(self.macro1, d.macro1, 0.0, 1.0),
            macro2: fin(self.macro2, d.macro2, 0.0, 1.0),
            macro3: fin(self.macro3, d.macro3, 0.0, 1.0),
            macro4: fin(self.macro4, d.macro4, 0.0, 1.0),
        }
    }

    /// Converts physical units (`s`, `Hz`) into exact normalized `[0..1]` knob coordinates matching `SamplerParams`.
    pub fn to_normalized_knob_map(&self) -> BTreeMap<String, f32> {
        let p = self.sanitized();
        let mut m = BTreeMap::new();
        m.insert("attack".to_string(), skew_to_norm(p.attack_s, 0.001, 5.0, -2.0));
        m.insert("decay".to_string(), skew_to_norm(p.decay_s, 0.001, 5.0, -2.0));
        m.insert("sustain".to_string(), p.sustain);
        m.insert("release".to_string(), skew_to_norm(p.release_s, 0.001, 10.0, -2.0));
        m.insert("cutoff".to_string(), skew_to_norm(p.cutoff_hz, 20.0, 20000.0, -2.0));
        m.insert("resonance".to_string(), ((p.resonance - 0.1) / 9.9).clamp(0.0, 1.0));
        m.insert("space_mix".to_string(), p.space_mix);
        m.insert("lfo_rate".to_string(), skew_to_norm(p.lfo_rate_hz, 0.1, 20.0, -1.5));
        m.insert("lfo_depth".to_string(), p.lfo_depth);
        m.insert("wt_pos".to_string(), p.wt_pos);
        m.insert("wt_warp".to_string(), p.wt_warp);
        m.insert("unison_voices".to_string(), f32::from(p.unison_voices));
        m.insert("unison_detune".to_string(), p.unison_detune);
        m.insert("sub_level".to_string(), p.sub_level);
        m.insert("osc_b_level".to_string(), p.osc_b_level);
        m.insert("fm_from_b".to_string(), p.fm_from_b);
        m.insert("drive".to_string(), p.drive);
        m.insert("ott".to_string(), p.ott);
        m.insert("macro1".to_string(), p.macro1);
        m.insert("macro2".to_string(), p.macro2);
        m.insert("macro3".to_string(), p.macro3);
        m.insert("macro4".to_string(), p.macro4);
        m
    }
}

/// Converts a plain physical value into `[0..1]` using nih-plug's `FloatRange::Skewed` formula.
pub fn skew_to_norm(value: f32, min: f32, max: f32, skew: f32) -> f32 {
    if !value.is_finite() || (max - min).abs() < 1e-9 {
        return 0.0;
    }
    let ratio = ((value.clamp(min, max) - min) / (max - min)).clamp(0.0, 1.0);
    let factor = 2.0_f32.powf(skew);
    ratio.powf(factor).clamp(0.0, 1.0)
}

/// Converts human-readable 5x5 modulation routes (`[{"source":"ENV2","target":"Cutoff"}]`)
/// into the compact DSP `mod_matrix_mask` bitmask.
pub fn mod_routes_to_bitmask(routes: &[ModRouteSpec]) -> u32 {
    let mut mask: u32 = 0;
    for r in routes {
        let src = match r.source.trim().to_ascii_lowercase().as_str() {
            "lfo1" | "lfo" | "lfo 1" => Some(0u32),
            "env2" | "env 2" | "envelope 2" => Some(1u32),
            "vel" | "velocity" => Some(2u32),
            "mod" | "modwheel" | "mod wheel" | "cc1" => Some(3u32),
            "key" | "keytrack" | "kbd" => Some(4u32),
            _ => None,
        };
        let dst = match r.target.trim().to_ascii_lowercase().as_str() {
            "pitch" | "tune" => Some(0u32),
            "cutoff" | "filter" | "freq" => Some(1u32),
            "wt" | "wt_pos" | "wavetable" | "warp" => Some(2u32),
            "pan" | "stereo" => Some(3u32),
            "amp" | "gain" | "level" | "volume" => Some(4u32),
            _ => None,
        };
        if let (Some(s), Some(d)) = (src, dst) {
            mask |= 1u32 << (s * 5 + d);
        }
    }
    mask
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalPresetEntry {
    pub id: String,
    pub name: String,
    #[serde(default = "default_pack_id")]
    pub pack: String,
    #[serde(default = "default_category")]
    pub category: String,
    #[serde(default = "default_author")]
    pub author: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub base_timbre: String,
    #[serde(default)]
    pub params: PhysicalPatchParams,
    #[serde(default)]
    pub mod_routes: Vec<ModRouteSpec>,
    #[serde(default)]
    pub matrix_mask: Option<u32>,
}

fn default_pack_id() -> String {
    "plucks".to_string()
}
fn default_category() -> String {
    "Synth".to_string()
}
fn default_author() -> String {
    "Gran Sabana Lab".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalPresetCatalog {
    pub schema_version: u32,
    pub catalog_version: u32,
    #[serde(default)]
    pub min_plugin_version: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub packs: Vec<ExternalPackInfo>,
    pub presets: Vec<ExternalPresetEntry>,
}

/// UI-ready preset entry serialized directly inside `InitMessage` so `oledEngine.ts`
/// hydrates remote & local JSON presets with zero extra math.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiCatalogPreset {
    pub id: String,
    pub name: String,
    pub pack: String,
    pub category: String,
    pub author: String,
    pub prompt: String,
    pub root: i32,
    pub arp: i32,
    #[serde(rename = "matrixMask")]
    pub matrix_mask: u32,
    pub base_timbre: u8,
    pub norm: BTreeMap<String, f32>,
    pub physical: PhysicalPatchParams,
    pub external: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadedPresetCatalog {
    pub catalog_version: u32,
    pub source: String,
    pub packs: Vec<ExternalPackInfo>,
    pub presets: Vec<UiCatalogPreset>,
}

impl ExternalPresetEntry {
    pub fn to_ui_preset(&self) -> UiCatalogPreset {
        let p = self.params.sanitized();
        let base_timbre_idx = if !self.base_timbre.trim().is_empty() {
            crate::fallback_synth::base_timbre_from_str(&self.base_timbre)
        } else {
            crate::fallback_synth::base_timbre_from_str(&self.prompt)
        };
        let effective_prompt = if !self.prompt.trim().is_empty() {
            self.prompt.trim().to_string()
        } else if let Some(tp) = crate::fallback_synth::base_timbre_prompt(base_timbre_idx) {
            tp.to_string()
        } else {
            self.name.trim().to_string()
        };
        let mask = self.matrix_mask.unwrap_or_else(|| {
            let from_routes = mod_routes_to_bitmask(&self.mod_routes);
            if from_routes > 0 {
                from_routes
            } else {
                (1u32 << 6) | (1u32 << 11)
            }
        });
        UiCatalogPreset {
            id: self.id.trim().to_string(),
            name: self.name.trim().to_string(),
            pack: self.pack.trim().to_string(),
            category: self.category.trim().to_string(),
            author: self.author.trim().to_string(),
            prompt: effective_prompt,
            root: p.root_note,
            arp: p.arp_mode,
            matrix_mask: mask,
            base_timbre: base_timbre_idx,
            norm: p.to_normalized_knob_map(),
            physical: p,
            external: true,
        }
    }
}

/// Validates and parses an external preset catalog JSON payload with strict safety guards.
pub fn parse_and_validate_catalog(raw_bytes: &[u8]) -> Result<ExternalPresetCatalog, String> {
    if raw_bytes.is_empty() {
        return Err("empty catalog payload".to_string());
    }
    if raw_bytes.len() > MAX_PRESET_CATALOG_BYTES {
        return Err(format!(
            "catalog exceeds maximum size ({} > {} bytes)",
            raw_bytes.len(),
            MAX_PRESET_CATALOG_BYTES
        ));
    }
    let mut catalog: ExternalPresetCatalog = serde_json::from_slice(raw_bytes)
        .map_err(|e| format!("invalid catalog JSON: {e}"))?;
    if catalog.schema_version != PRESET_CATALOG_SCHEMA_VERSION {
        return Err(format!(
            "unsupported catalog schema_version {} (expected {})",
            catalog.schema_version, PRESET_CATALOG_SCHEMA_VERSION
        ));
    }
    catalog.presets.retain(|p| !p.id.trim().is_empty() && !p.name.trim().is_empty());
    if catalog.presets.is_empty() {
        return Err("catalog contains zero valid presets".to_string());
    }
    Ok(catalog)
}

/// Returns the embedded fallback catalog bundled inside the binary.
pub fn embedded_preset_catalog() -> ExternalPresetCatalog {
    parse_and_validate_catalog(EMBEDDED_PRESET_CATALOG_JSON.as_bytes())
        .expect("embedded presets/catalog.v1.json must always be valid")
}

/// Returns `%APPDATA%/Tepui/Presets` (or platform equivalent) for local cache and `custom_bank.json`.
pub fn preset_catalog_dir() -> PathBuf {
    let base = std::env::var("APPDATA")
        .or_else(|_| std::env::var("LOCALAPPDATA"))
        .or_else(|_| std::env::var("HOME").map(|h| format!("{h}/.config")))
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let dir = base.join("Tepui").join("Presets");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Loads the effective catalog from a specific directory (testable without mutating user AppData):
/// embedded fallback -> newer `catalog_cache.json` -> hot-reload `custom_bank.json` at top priority.
pub fn load_effective_preset_catalog_from_dir(dir: &Path) -> LoadedPresetCatalog {
    let embedded = embedded_preset_catalog();
    let mut active = embedded.clone();
    let mut source = "embedded".to_string();

    let cache_path = dir.join("catalog_cache.json");
    if let Ok(bytes) = std::fs::read(&cache_path) {
        if let Ok(cached) = parse_and_validate_catalog(&bytes) {
            if cached.catalog_version >= embedded.catalog_version {
                active = cached;
                source = "ota-cache".to_string();
            }
        }
    }

    let mut ui_presets: Vec<UiCatalogPreset> = active.presets.iter().map(|p| p.to_ui_preset()).collect();
    let mut packs = active.packs;

    let custom_path = dir.join("custom_bank.json");
    if let Ok(bytes) = std::fs::read(&custom_path) {
        if let Ok(custom) = parse_and_validate_catalog(&bytes) {
            let mut merged: Vec<UiCatalogPreset> = custom
                .presets
                .iter()
                .map(|p| {
                    let mut up = p.to_ui_preset();
                    if up.author.is_empty() {
                        up.author = "Custom Local".to_string();
                    }
                    up
                })
                .collect();
            for existing in ui_presets {
                if !merged.iter().any(|c| c.id == existing.id) {
                    merged.push(existing);
                }
            }
            for cp in custom.packs {
                if !packs.iter().any(|p| p.id == cp.id) {
                    packs.push(cp);
                }
            }
            ui_presets = merged;
            source = format!("{source}+custom");
        }
    }

    LoadedPresetCatalog {
        catalog_version: active.catalog_version,
        source,
        packs,
        presets: ui_presets,
    }
}

/// Loads the effective preset catalog from `%APPDATA%/Tepui/Presets`.
pub fn load_effective_preset_catalog() -> LoadedPresetCatalog {
    load_effective_preset_catalog_from_dir(&preset_catalog_dir())
}

/// Returns the active OTA catalog URL (`TEPUI_PRESET_CATALOG_URL` or default GitHub/Edge URL).
pub fn remote_preset_catalog_url() -> String {
    std::env::var("TEPUI_PRESET_CATALOG_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
        .unwrap_or_else(|| DEFAULT_REMOTE_PRESET_CATALOG_URL.to_string())
}

/// Performs one non-fatal conditional HTTP fetch (`If-None-Match` / `ETag`) and atomically updates `catalog_cache.json`.
pub fn sync_remote_preset_catalog_once(url: &str, dir: &Path) -> Result<bool, String> {
    let _ = std::fs::create_dir_all(dir);
    let etag_path = dir.join("catalog_etag.txt");
    let cache_path = dir.join("catalog_cache.json");
    let tmp_body = dir.join("catalog_cache.json.tmp");
    let tmp_hdr = dir.join("catalog_headers.tmp");

    let existing_etag = std::fs::read_to_string(&etag_path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut cmd = Command::new("curl");
    cmd.args([
        "-sS",
        "-L",
        "--max-time",
        "3",
        "--connect-timeout",
        "2",
        "-w",
        "%{http_code}",
        "-D",
    ])
    .arg(&tmp_hdr)
    .arg("-o")
    .arg(&tmp_body);

    if let Some(etag) = &existing_etag {
        if cache_path.exists() {
            cmd.arg("-H").arg(format!("If-None-Match: {etag}"));
        }
    }
    cmd.arg(url);

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd
        .output()
        .map_err(|e| format!("curl spawn failed: {e}"))?;
    let status = String::from_utf8_lossy(&output.stdout).trim().to_string();

    if status == "304" {
        let _ = std::fs::remove_file(&tmp_body);
        let _ = std::fs::remove_file(&tmp_hdr);
        return Ok(false);
    }
    if status != "200" {
        let _ = std::fs::remove_file(&tmp_body);
        let _ = std::fs::remove_file(&tmp_hdr);
        return Err(format!("HTTP status {status}"));
    }

    let bytes = std::fs::read(&tmp_body).map_err(|e| format!("read tmp body failed: {e}"))?;
    let _validated = parse_and_validate_catalog(&bytes)?;

    // Atomic swap on disk so concurrent DAW instances never observe partial JSON
    let _ = std::fs::remove_file(&cache_path);
    std::fs::rename(&tmp_body, &cache_path)
        .map_err(|e| format!("atomic rename failed: {e}"))?;

    if let Ok(hdrs) = std::fs::read_to_string(&tmp_hdr) {
        for line in hdrs.lines() {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("etag:") {
                let val = line[5..].trim();
                if !val.is_empty() {
                    let _ = std::fs::write(&etag_path, val);
                }
                break;
            }
        }
    }
    let _ = std::fs::remove_file(&tmp_hdr);
    Ok(true)
}

/// Spawns a one-time silent background thread to refresh the OTA preset cache without blocking audio or UI.
pub fn spawn_background_preset_catalog_sync() {
    if std::env::var("TEPUI_DISABLE_OTA_PRESETS")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return;
    }
    if BACKGROUND_SYNC_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let url = remote_preset_catalog_url();
    let dir = preset_catalog_dir();
    let _ = std::thread::Builder::new()
        .name("tepui-preset-ota".to_string())
        .spawn(move || {
            let _ = sync_remote_preset_catalog_once(&url, &dir);
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_embedded_catalog_parses_validates_and_converts_physical_to_norm() {
        let cat = embedded_preset_catalog();
        assert_eq!(cat.schema_version, PRESET_CATALOG_SCHEMA_VERSION);
        assert!(cat.presets.len() >= 12);

        let marimba = cat
            .presets
            .iter()
            .find(|p| p.id == "ext_chonta_wood_marimba_v2")
            .expect("Chonta Wood Marimba v2 must exist in embedded catalog");
        let ui = marimba.to_ui_preset();
        assert_eq!(ui.base_timbre, 1);
        assert_eq!(ui.arp, 0);
        assert_eq!(ui.root, 60);
        assert_eq!(ui.matrix_mask, (1u32 << 6) | (1u32 << 14));

        // Verify Skewed(-2.0) physical-to-norm conversion matches real Ableton measurements:
        // Decay 0.425 s -> ~0.540; Cutoff 2970 Hz -> ~0.620
        let decay_norm = ui.norm["decay"];
        let cutoff_norm = ui.norm["cutoff"];
        assert!(
            (decay_norm - 0.540).abs() < 0.015,
            "expected decay norm ~0.540, got {decay_norm}"
        );
        assert!(
            (cutoff_norm - 0.620).abs() < 0.015,
            "expected cutoff norm ~0.620, got {cutoff_norm}"
        );
    }

    #[test]
    fn test_local_cache_and_custom_bank_override_and_invalid_json_is_rejected() {
        let dir = std::env::temp_dir().join(format!(
            "tepui_catalog_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Corrupt cache must safely fall back to embedded catalog
        std::fs::write(dir.join("catalog_cache.json"), b"{not-json").unwrap();
        let fallback = load_effective_preset_catalog_from_dir(&dir);
        assert_eq!(fallback.source, "embedded");
        assert!(fallback.presets.len() >= 12);

        // 2. Valid newer OTA cache overrides embedded
        let ota_json = r#"{
            "schema_version": 1,
            "catalog_version": 9,
            "packs": [{"id": "mallets", "name": "Mallets & Marimbas", "icon": "W"}],
            "presets": [{
                "id": "ota_test_marimba",
                "name": "OTA Live Marimba",
                "pack": "mallets",
                "base_timbre": "Chonta Wood Marimba",
                "params": {"decay_s": 0.45, "cutoff_hz": 3200.0}
            }]
        }"#;
        std::fs::write(dir.join("catalog_cache.json"), ota_json).unwrap();
        let loaded_ota = load_effective_preset_catalog_from_dir(&dir);
        assert_eq!(loaded_ota.source, "ota-cache");
        assert_eq!(loaded_ota.catalog_version, 9);
        assert_eq!(loaded_ota.presets[0].id, "ota_test_marimba");

        // 3. Local custom_bank.json hot-reload prepends custom presets with top priority
        let custom_json = r#"{
            "schema_version": 1,
            "catalog_version": 1,
            "presets": [{
                "id": "my_studio_patch",
                "name": "David Studio Pluck",
                "pack": "plucks",
                "base_timbre": "Karplus Concert Harp",
                "params": {"decay_s": 0.50, "cutoff_hz": 4800.0}
            }]
        }"#;
        std::fs::write(dir.join("custom_bank.json"), custom_json).unwrap();
        let loaded_custom = load_effective_preset_catalog_from_dir(&dir);
        assert_eq!(loaded_custom.source, "ota-cache+custom");
        assert_eq!(loaded_custom.presets[0].id, "my_studio_patch");
        assert_eq!(loaded_custom.presets[0].base_timbre, 3);

        // 4. Schema mismatch must be rejected
        assert!(parse_and_validate_catalog(br#"{"schema_version":99,"catalog_version":1,"presets":[]}"#).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_mod_routes_to_bitmask_maps_human_names_cleanly() {
        let routes = vec![
            ModRouteSpec {
                source: "ENV2".to_string(),
                target: "Cutoff".to_string(),
            },
            ModRouteSpec {
                source: "LFO1".to_string(),
                target: "WT".to_string(),
            },
            ModRouteSpec {
                source: "VEL".to_string(),
                target: "Amp".to_string(),
            },
        ];
        let mask = mod_routes_to_bitmask(&routes);
        assert_eq!(mask, (1u32 << 6) | (1u32 << 2) | (1u32 << 14));
    }
}
