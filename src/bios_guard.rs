use crate::config::BiosPolicy;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Security::PSID;
use windows::Win32::System::EventLog::{
    DeregisterEventSource, RegisterEventSourceW, ReportEventW, EVENTLOG_ERROR_TYPE,
    EVENTLOG_INFORMATION_TYPE, EVENTLOG_WARNING_TYPE,
};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct StateFile {
    pub board_id: String,
    pub bios_version: String,
    pub last_probe_utc: String,
    pub last_observed_undervolt_mv: Option<i16>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompatibilityIdentity {
    pub board_id: String,
    pub thermal_policy: u8,
    pub bios_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WritePermission {
    Allowed,
    AllowedWithWarning(String),
    BlockedReadOnly(String),
}

pub fn is_bios_verified(verified_bios_versions: &[String], current_bios: &str) -> bool {
    let cur = current_bios.trim();
    verified_bios_versions
        .iter()
        .any(|v| !v.trim().is_empty() && v.trim().eq_ignore_ascii_case(cur))
}

pub fn evaluate_bios_compatibility(
    expected_board_id: &str,
    verified_bios_versions: &[String],
    policy: BiosPolicy,
    observed: &CompatibilityIdentity,
) -> WritePermission {
    if !observed
        .board_id
        .trim()
        .eq_ignore_ascii_case(expected_board_id.trim())
    {
        return WritePermission::BlockedReadOnly(format!(
            "Anakart uyuşmazlığı: beklenen='{expected_board_id}', algılanan='{}' — güvenlik için yazma engellendi",
            observed.board_id
        ));
    }
    if observed.thermal_policy != 1 {
        return WritePermission::BlockedReadOnly(format!(
            "Beklenen Thermal Policy V1 yerine V{} döndü — güvenlik için yazma engellendi",
            observed.thermal_policy
        ));
    }
    if is_bios_verified(verified_bios_versions, &observed.bios_version) {
        return WritePermission::Allowed;
    }

    match policy {
        BiosPolicy::Strict => WritePermission::BlockedReadOnly(format!(
            "BIOS '{}' doğrulanmış listede ({:?}) değil ve bios_policy='strict' aktif — yazma engellendi. Önce 'victus-ctl probe' çalıştırıp doğrulayın, ardından config.toml içindeki system.verified_bios_versions listesine ekleyin.",
            observed.bios_version, verified_bios_versions
        )),
        BiosPolicy::WarnAndVerify => WritePermission::AllowedWithWarning(format!(
            "BIOS '{}' doğrulanmış listede ({:?}) değil (bios_policy='warn_and_verify'). 0x28 policy=V1 doğrulandı; her WMI dönüş kodu katı denetlenecek.",
            observed.bios_version, verified_bios_versions
        )),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct GuardReport {
    pub board_matches: bool,
    pub expected_board_id: String,
    pub observed_board_id: String,
    pub bios_status: String,
    pub bios_changed: bool,
    pub bios_in_verified_list: bool,
    pub is_first_run: bool,
    pub previous_bios_version: Option<String>,
    pub current_bios_version: String,
}

#[derive(Debug, Clone, Copy)]
pub enum EventLevel {
    Info,
    Warning,
    Error,
}

pub fn check_readonly(
    state_path: &Path,
    expected_board_id: &str,
    verified_bios_versions: &[String],
    observed_board_id: &str,
    current_bios_version: &str,
) -> GuardReport {
    let board_matches = observed_board_id
        .trim()
        .eq_ignore_ascii_case(expected_board_id.trim());
    let bios_in_verified_list = is_bios_verified(verified_bios_versions, current_bios_version);

    let previous = fs::read_to_string(state_path)
        .ok()
        .and_then(|s| serde_json::from_str::<StateFile>(&s).ok());

    let (bios_status, bios_changed, is_first_run, previous_bios_version) = match previous {
        None => (
            "İlk çalıştırma (state.json henüz yok)".into(),
            false,
            true,
            None,
        ),
        Some(st) => {
            let changed = !st
                .bios_version
                .trim()
                .eq_ignore_ascii_case(current_bios_version.trim());
            if changed {
                (
                    format!(
                        "UYARI: BIOS değişti ({} -> {}) — undervolt sıfırlanmış olabilir!",
                        st.bios_version, current_bios_version
                    ),
                    true,
                    false,
                    Some(st.bios_version),
                )
            } else {
                (
                    "Eşleşti (değişiklik yok)".into(),
                    false,
                    false,
                    Some(st.bios_version),
                )
            }
        }
    };

    GuardReport {
        board_matches,
        expected_board_id: expected_board_id.to_string(),
        observed_board_id: observed_board_id.to_string(),
        bios_status,
        bios_changed,
        bios_in_verified_list,
        is_first_run,
        previous_bios_version,
        current_bios_version: current_bios_version.to_string(),
    }
}

pub fn save_state(state_path: &Path, state: &StateFile) -> Result<(), String> {
    if let Some(parent) = state_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "state.json dizini oluşturulamadı ({}): {e}",
                    parent.display()
                )
            })?;
        }
    }
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| format!("state.json serileştirme hatası: {e}"))?;
    let tmp_path = state_path.with_extension("json.tmp");
    fs::write(&tmp_path, &json)
        .map_err(|e| format!("state.json.tmp yazılamadı ({}): {e}", tmp_path.display()))?;
    if fs::rename(&tmp_path, state_path).is_err() {
        // Windows fs::rename may fail if destination exists; fall back to direct write + cleanup.
        fs::write(state_path, &json)
            .map_err(|e| format!("state.json yazılamadı ({}): {e}", state_path.display()))?;
        let _ = fs::remove_file(&tmp_path);
    }
    Ok(())
}

/// Formats current UTC time as `YYYY-MM-DDTHH:MM:SSZ` without adding external date crates.
pub fn current_utc_rfc3339_approx() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_unix_utc(secs)
}

fn format_unix_utc(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let rem = epoch_secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// Best-effort write to Windows Application Event Log under source `"victus-ctl"`.
pub fn log_windows_event(level: EventLevel, event_id: u32, message: &str) {
    let source = HSTRING::from("victus-ctl");
    let msg = HSTRING::from(message);
    let wtype = match level {
        EventLevel::Info => EVENTLOG_INFORMATION_TYPE,
        EventLevel::Warning => EVENTLOG_WARNING_TYPE,
        EventLevel::Error => EVENTLOG_ERROR_TYPE,
    };

    unsafe {
        if let Ok(handle) = RegisterEventSourceW(PCWSTR::null(), PCWSTR(source.as_ptr())) {
            let strings = [PCWSTR(msg.as_ptr())];
            if let Err(e) = ReportEventW(
                handle,
                wtype,
                0,
                event_id,
                PSID::default(),
                0,
                Some(&strings),
                None,
            ) {
                tracing::debug!("ReportEventW({event_id}) atlandı: {e}");
            }
            let _ = DeregisterEventSource(handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_unix_epoch_utc_accurately() {
        assert_eq!(format_unix_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_utc(1_736_726_400), "2025-01-13T00:00:00Z");
    }

    #[test]
    fn save_state_roundtrip_and_bios_change_detection() {
        let mut path = std::env::temp_dir();
        path.push(format!("victus_ctl_guard_test_{}.json", std::process::id()));
        let _ = fs::remove_file(&path);

        let verified = vec!["F.15".to_string()];
        let first = check_readonly(&path, "8C99", &verified, "8C99", "F.15");
        assert!(first.is_first_run);
        assert!(!first.bios_changed);
        assert!(first.bios_in_verified_list);

        let st = StateFile {
            board_id: "8C99".into(),
            bios_version: "F.15".into(),
            last_probe_utc: "2026-12-19T13:00:00Z".into(),
            last_observed_undervolt_mv: Some(-165),
        };
        save_state(&path, &st).expect("save_state must succeed");

        let same = check_readonly(&path, "8C99", &verified, "8C99", "F.15");
        assert!(!same.is_first_run);
        assert!(!same.bios_changed);
        assert!(same.bios_in_verified_list);
        assert_eq!(same.previous_bios_version.as_deref(), Some("F.15"));

        let changed = check_readonly(&path, "8C99", &verified, "8C99", "F.16");
        assert!(!changed.is_first_run);
        assert!(changed.bios_changed);
        assert!(!changed.bios_in_verified_list);
        assert!(changed.bios_status.contains("F.15 -> F.16"));

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn bios_compatibility_policy_enforces_strict_and_warn() {
        let verified = vec!["F.15".to_string()];
        let ok_id = CompatibilityIdentity {
            board_id: "8C99".into(),
            thermal_policy: 1,
            bios_version: "F.15".into(),
        };
        assert_eq!(
            evaluate_bios_compatibility("8C99", &verified, BiosPolicy::Strict, &ok_id),
            WritePermission::Allowed
        );
        assert_eq!(
            evaluate_bios_compatibility("8C99", &verified, BiosPolicy::WarnAndVerify, &ok_id),
            WritePermission::Allowed
        );

        let f16 = CompatibilityIdentity {
            board_id: "8C99".into(),
            thermal_policy: 1,
            bios_version: "F.16".into(),
        };
        assert!(matches!(
            evaluate_bios_compatibility("8C99", &verified, BiosPolicy::Strict, &f16),
            WritePermission::BlockedReadOnly(_)
        ));
        assert!(matches!(
            evaluate_bios_compatibility("8C99", &verified, BiosPolicy::WarnAndVerify, &f16),
            WritePermission::AllowedWithWarning(_)
        ));

        let wrong_board = CompatibilityIdentity {
            board_id: "8B12".into(),
            thermal_policy: 1,
            bios_version: "F.15".into(),
        };
        assert!(matches!(
            evaluate_bios_compatibility("8C99", &verified, BiosPolicy::WarnAndVerify, &wrong_board),
            WritePermission::BlockedReadOnly(_)
        ));

        let wrong_policy = CompatibilityIdentity {
            board_id: "8C99".into(),
            thermal_policy: 2,
            bios_version: "F.15".into(),
        };
        assert!(matches!(
            evaluate_bios_compatibility(
                "8C99",
                &verified,
                BiosPolicy::WarnAndVerify,
                &wrong_policy
            ),
            WritePermission::BlockedReadOnly(_)
        ));
    }
}
