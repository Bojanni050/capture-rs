//! Onthoudt dat de shipper áán stond, ook als `capture.toml` verdwijnt.
//!
//! Aanleiding (2026-12-01): na de reinstall van 25 november was
//! `%LOCALAPPDATA%\Capture\capture.toml` weg. `ShipConfig::default()` zet
//! `enabled` op `false`, dus de shipper startte nooit meer — zonder error,
//! zonder logregel. Er bleef een week aan observaties lokaal staan en
//! Kairos in Gaia-Cloud stond stil op 24 november.
//!
//! De cursor (`ship_cursor`) overleeft zo'n upgrade wel, want die staat in de
//! database. Dit bestand doet hetzelfde voor de instellingen zelf: endpoint,
//! interval en (met DPAPI versleuteld) de bearer-token. Zo hervat Capture na
//! een herinstallatie waar het gebleven was, en loopt de achterstand gewoon
//! mee in de eerstvolgende ronde.
//!
//! Expliciet uitzetten in de config blijft geldig: alleen als de
//! `[ship]`-sectie helemaal ontbreekt, wordt de opgeslagen stand gebruikt.

use crate::config::{Config, ShipConfig};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Naast de database, dus in de map die een upgrade overleeft.
pub const FILE_NAME: &str = "ship_state.json";

/// Waar de effectieve scheepsinstellingen vandaan komen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// `[ship]` in capture.toml.
    Config,
    /// Opgeslagen stand, omdat de config geen `[ship]`-sectie (meer) heeft.
    State,
    /// Uit; er wordt niets verstuurd.
    Off,
}

impl Origin {
    /// Kort label voor logs en `/api/status`.
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Config => "config",
            Origin::State => "state",
            Origin::Off => "off",
        }
    }
}

/// Wat we onthouden over de shipper.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ShipState {
    pub enabled: bool,
    pub endpoint: String,
    pub interval_secs: f64,
    /// Met DPAPI versleutelde bearer-token, hex-gecodeerd. Alleen leesbaar
    /// voor dezelfde Windows-gebruiker op dezelfde machine.
    pub token_dpapi: Option<String>,
    pub saved_at: i64,
}

pub fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE_NAME)
}

pub fn load(path: &Path) -> Option<ShipState> {
    let raw = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<ShipState>(&raw) {
        Ok(state) => Some(state),
        Err(e) => {
            tracing::warn!(error = %e, pad = %path.display(), "scheepsstand onleesbaar; genegeerd");
            None
        }
    }
}

pub fn save(path: &Path, state: &ShipState) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let raw = serde_json::to_string_pretty(state)?;
    std::fs::write(path, raw)
        .with_context(|| format!("scheepsstand schrijven mislukt: {}", path.display()))?;
    Ok(())
}

/// Heeft het configbestand een `[ship]`-sectie? Een ontbrekend bestand telt
/// als "geen sectie" — dan mag de opgeslagen stand het overnemen.
fn has_ship_section(config_path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(config_path) else {
        return false;
    };
    raw.lines().any(|line| {
        let line = line.trim();
        line.starts_with("[ship]")
            || line.starts_with("[ship.")
            || line.starts_with("ship =")
            || line.starts_with("ship=")
    })
}

fn snapshot(ship: &ShipConfig, previous: Option<&ShipState>) -> Result<ShipState> {
    // Een token uit de config wint; anders houdt hij de al onthouden token.
    let token = match ship.auth_token.as_deref().map(str::trim) {
        Some(token) if !token.is_empty() => Some(token.to_string()),
        _ => previous.and_then(|state| state.token().ok().flatten()),
    };
    Ok(ShipState {
        enabled: ship.enabled,
        endpoint: ship.endpoint.clone(),
        interval_secs: ship.interval_secs,
        token_dpapi: token.as_deref().map(protect).transpose()?,
        saved_at: chrono::Local::now().timestamp(),
    })
}

/// Past de effectieve scheepsinstellingen toe op `cfg`, met de opgeslagen
/// stand als vangnet. Geeft terug waar ze vandaan komen.
pub fn resume(cfg: &mut Config, config_path: &Path) -> Result<Origin> {
    let path = state_path(&cfg.resolved_data_dir()?);
    let previous = load(&path);

    if cfg.ship.enabled {
        let state = snapshot(&cfg.ship, previous.as_ref())?;
        if let Err(e) = save(&path, &state) {
            tracing::warn!(error = %e, "scheepsstand niet opgeslagen");
        }
        return Ok(Origin::Config);
    }

    if has_ship_section(config_path) {
        // Expliciet uit in de config: respecteren en onthouden, zodat een
        // latere verdwenen config dit niet stilletjes weer aanzet.
        if let Some(mut state) = previous
            && state.enabled
        {
            state.enabled = false;
            state.saved_at = chrono::Local::now().timestamp();
            let _ = save(&path, &state);
        }
        return Ok(Origin::Off);
    }

    let Some(state) = previous.filter(|state| state.enabled) else {
        return Ok(Origin::Off);
    };

    cfg.ship.enabled = true;
    cfg.ship.resumed_from_state = true;
    if !state.endpoint.trim().is_empty() {
        cfg.ship.endpoint = state.endpoint.clone();
    }
    if state.interval_secs >= 10.0 {
        cfg.ship.interval_secs = state.interval_secs;
    }
    if cfg.ship.resolved_token().is_none() {
        match state.token() {
            Ok(Some(token)) => cfg.ship.auth_token = Some(token),
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, "onthouden token niet te ontsleutelen"),
        }
    }
    tracing::warn!(
        endpoint = cfg.ship.endpoint,
        pad = %config_path.display(),
        "geen [ship]-sectie in de config; shipper hervat met de onthouden instellingen"
    );
    Ok(Origin::State)
}

impl ShipState {
    /// Ontsleutelt de onthouden token (None als er geen is).
    pub fn token(&self) -> Result<Option<String>> {
        match self.token_dpapi.as_deref() {
            Some(hex) if !hex.trim().is_empty() => unprotect(hex).map(Some),
            _ => Ok(None),
        }
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn hex_decode(raw: &str) -> Result<Vec<u8>> {
    let raw = raw.trim();
    if !raw.len().is_multiple_of(2) {
        anyhow::bail!("hexwaarde heeft oneven lengte");
    }
    (0..raw.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&raw[i..i + 2], 16).context("hexwaarde ongeldig"))
        .collect()
}

/// Versleutelt met Windows DPAPI (gebruikersgebonden). Zonder Windows blijft
/// de token onthouden noch hersteld — dan geldt gewoon de config.
#[cfg(windows)]
fn protect(plain: &str) -> Result<String> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    };
    let mut input = plain.as_bytes().to_vec();
    let blob_in = CRYPT_INTEGER_BLOB {
        cbData: input.len() as u32,
        pbData: input.as_mut_ptr(),
    };
    let mut blob_out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(
            &blob_in,
            windows::core::PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut blob_out,
        )
        .context("DPAPI-versleuteling mislukt")?;
        let bytes = std::slice::from_raw_parts(blob_out.pbData, blob_out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(blob_out.pbData as *mut core::ffi::c_void)));
        Ok(hex_encode(&bytes))
    }
}

#[cfg(windows)]
fn unprotect(hex: &str) -> Result<String> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };
    let mut input = hex_decode(hex)?;
    let blob_in = CRYPT_INTEGER_BLOB {
        cbData: input.len() as u32,
        pbData: input.as_mut_ptr(),
    };
    let mut blob_out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(
            &blob_in,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut blob_out,
        )
        .context("DPAPI-ontsleuteling mislukt (andere gebruiker of machine?)")?;
        let bytes = std::slice::from_raw_parts(blob_out.pbData, blob_out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(blob_out.pbData as *mut core::ffi::c_void)));
        String::from_utf8(bytes).context("ontsleutelde token is geen tekst")
    }
}

#[cfg(not(windows))]
fn protect(_plain: &str) -> Result<String> {
    anyhow::bail!("DPAPI is alleen op Windows beschikbaar")
}

#[cfg(not(windows))]
fn unprotect(_hex: &str) -> Result<String> {
    anyhow::bail!("DPAPI is alleen op Windows beschikbaar")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_in(dir: &Path, with_ship: Option<bool>) -> (Config, PathBuf) {
        let mut cfg = Config {
            data_dir: Some(dir.to_path_buf()),
            ..Config::default()
        };
        // `Config::load` leest het bestand; hier zetten we hetzelfde in de
        // struct, zodat de test dezelfde toestand ziet.
        match with_ship {
            Some(true) => {
                cfg.ship.enabled = true;
                cfg.ship.endpoint = "http://127.0.0.1:9/api/ingest/capture".into();
            }
            _ => cfg.ship.enabled = false,
        }
        let path = dir.join("capture.toml");
        let raw = match with_ship {
            Some(false) => "[ship]\nenabled = false\n",
            Some(true) => {
                "[ship]\nenabled = true\nendpoint = \"http://127.0.0.1:9/api/ingest/capture\"\n"
            }
            None => "[capture]\ninterval_secs = 5.0\n",
        };
        std::fs::write(&path, raw).unwrap();
        cfg.validate().unwrap();
        (cfg, path)
    }

    #[test]
    fn dpapi_rondekeep() {
        let token = "geheime-token-123";
        let sealed = protect(token).unwrap();
        assert_ne!(sealed, token);
        assert_eq!(unprotect(&sealed).unwrap(), token);
    }

    #[test]
    fn stand_schrijven_en_lezen() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_path(dir.path());
        let state = ShipState {
            enabled: true,
            endpoint: "http://x/api/ingest/capture".into(),
            interval_secs: 300.0,
            token_dpapi: Some(protect("abc").unwrap()),
            saved_at: 0,
        };
        save(&path, &state).unwrap();
        let back = load(&path).unwrap();
        assert!(back.enabled);
        assert_eq!(back.endpoint, "http://x/api/ingest/capture");
        assert_eq!(back.token().unwrap().unwrap(), "abc");
    }

    #[test]
    fn aanzetten_wordt_onthouden() {
        let dir = tempfile::tempdir().unwrap();
        let (mut cfg, path) = config_in(dir.path(), Some(true));
        cfg.ship.auth_token = Some("token-uit-config".into());
        assert_eq!(resume(&mut cfg, &path).unwrap(), Origin::Config);
        let state = load(&state_path(dir.path())).expect("stand opgeslagen");
        assert!(state.enabled);
        assert_eq!(state.token().unwrap().unwrap(), "token-uit-config");
    }

    #[test]
    fn ontbrekende_sectie_hervat() {
        let dir = tempfile::tempdir().unwrap();
        // Eerste start: shipper aan via de config.
        let (mut cfg, path) = config_in(dir.path(), Some(true));
        cfg.ship.auth_token = Some("blijft-bewaard".into());
        resume(&mut cfg, &path).unwrap();

        // Upgrade: capture.toml terug naar een bestand zonder [ship].
        let (mut cfg, path) = config_in(dir.path(), None);
        assert!(!cfg.ship.enabled);
        assert_eq!(resume(&mut cfg, &path).unwrap(), Origin::State);
        assert!(cfg.ship.enabled);
        assert_eq!(cfg.ship.endpoint, "http://127.0.0.1:9/api/ingest/capture");
        assert_eq!(cfg.ship.auth_token.as_deref(), Some("blijft-bewaard"));
    }

    #[test]
    fn expliciet_uit_wint_van_de_stand() {
        let dir = tempfile::tempdir().unwrap();
        let (mut cfg, path) = config_in(dir.path(), Some(true));
        resume(&mut cfg, &path).unwrap();

        let (mut cfg, path) = config_in(dir.path(), Some(false));
        assert_eq!(resume(&mut cfg, &path).unwrap(), Origin::Off);
        assert!(!cfg.ship.enabled);

        // En een daarna verdwenen config zet het niet stilletjes weer aan.
        std::fs::remove_file(&path).unwrap();
        let (mut cfg, path) = config_in(dir.path(), None);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(resume(&mut cfg, &path).unwrap(), Origin::Off);
        assert!(!cfg.ship.enabled);
    }

    #[test]
    fn zonder_stand_en_zonder_sectie_blijft_uit() {
        let dir = tempfile::tempdir().unwrap();
        let (mut cfg, path) = config_in(dir.path(), None);
        assert_eq!(resume(&mut cfg, &path).unwrap(), Origin::Off);
        assert!(!cfg.ship.enabled);
    }
}
