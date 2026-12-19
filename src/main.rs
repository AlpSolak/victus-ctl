mod bios_guard;
mod config;
mod daemon;
mod fan_curve;
mod sensors;
mod service;
mod watchdog;
mod wmi_bios;

use crate::bios_guard::{
    evaluate_bios_compatibility, is_bios_verified, log_windows_event, CompatibilityIdentity,
    EventLevel, WritePermission,
};
use crate::config::{AppConfig, BiosPolicy, DegradedCpuBehavior};
use crate::daemon::DaemonOptions;
use crate::fan_curve::{apply_coupled_offset, FanControllerState};
use crate::sensors::{read_battery_status, SensorHub};
use crate::service::ServiceOptions;
use crate::wmi_bios::{
    build_undervolt_payload, decode_voltage_offset, hex_bytes, is_process_elevated,
    validate_fan_level, ThermalModeV1, WmiClient, HW_MAX_FAN1_LEVEL, HW_MAX_FAN2_LEVEL,
};
use clap::{Parser, Subcommand};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "victus-ctl",
    version,
    about = "HP Victus 16-r1049nt (8C99) için ultra-hafif headless OGH alternatifi"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Salt okunur sistem, WMI, fan tablosu, sensör ve BIOS undervolt probu (hiçbir yazma yapmaz).
    Probe {
        /// Yapılandırma dosyası yolu
        #[arg(long, default_value = "config.toml")]
        config: PathBuf,
        /// BIOS durum dosyası yolu (yalnızca okunur)
        #[arg(long, default_value = "state.json")]
        state: PathBuf,
        /// 1 sn aralıklı canlı karşılaştırma modu (OGH / HWiNFO64 eşleştirmesi için)
        #[arg(long)]
        watch: bool,
        /// --watch yenileme aralığı (ms)
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,
        /// Tek seferlik çıktıyı JSON olarak yazdır
        #[arg(long)]
        json: bool,
    },
    /// Thermal Policy V1 güç/termal modunu ayarlar (0x1A: yalnızca 0x30/0x31/0x50; 0x01 yasak).
    SetMode {
        /// Hedef mod: performance (0x31), default/balanced (0x30), cool (0x50)
        mode: String,
        /// Fan kontrolünü BIOS otomatiğine devret (byte[2] = 1)
        #[arg(long)]
        bios_fan_auto: bool,
        #[arg(long, default_value = "config.toml")]
        config: PathBuf,
    },
    /// GPU güç parametrelerini ayarlar (0x22: cTGP, PPAB, D-state, GPS eşiği).
    SetGpuPower {
        /// Ön ayar: max ([1,1,1,87]) veya balanced ([1,0,1,87])
        #[arg(long, default_value = "max")]
        preset: String,
        #[arg(long)]
        ctgp: Option<bool>,
        #[arg(long)]
        ppab: Option<bool>,
        #[arg(long)]
        d_state: Option<u8>,
        #[arg(long)]
        gps: Option<u8>,
        #[arg(long, default_value = "config.toml")]
        config: PathBuf,
    },
    /// Smart Performance Gain offset değerini ayarlar (0x29: 0..=15 W + 0x2A geri okuma).
    SetPowerGain {
        /// Taban concurrent TDP üzerine eklenecek watt (0..=15)
        gain_w: u8,
        #[arg(long, default_value = "config.toml")]
        config: PathBuf,
    },
    /// Maximum Battery Drain yazılımsal eşik doğrulaması (WMI komutu değildir).
    SetBatteryDrain {
        /// İzin verilen maksimum pil düşüşü yüzdesi (10..=40)
        drain_pct: u8,
        #[arg(long, default_value = "config.toml")]
        config: PathBuf,
    },
    /// Manuel fan seviyesi yazar (0x2E; 1..=17 yasaktır, yalnızca 0 veya >=18).
    SetFan {
        /// CPU fan seviyesi (x100 RPM: 0 veya 18..=58)
        fan1: u8,
        /// Opsiyonel GPU fan seviyesi (verilmezse coupled offset uygulanır)
        fan2: Option<u8>,
        /// Yazma sonrası 0x2D geri okuma bekleme süresi (ms)
        #[arg(long, default_value_t = 2000)]
        wait_ms: u64,
        #[arg(long, default_value = "config.toml")]
        config: PathBuf,
    },
    /// Max Fan'ı kapatır, güvenli park devri yazar ve fan kontrolünü BIOS otomatiğine devreder (0x27=0, 0x2E park, 0x1A bios_auto=1).
    RestoreAuto {
        /// Devir sonrası korunacak Thermal Policy V1 modu
        #[arg(long, default_value = "performance")]
        mode: String,
        /// Devir sonrası 0x2D geri okuma bekleme süresi (ms)
        #[arg(long, default_value_t = 1500)]
        wait_ms: u64,
        #[arg(long, default_value = "config.toml")]
        config: PathBuf,
    },
    /// Arka plan fan/güç/watchdog/keep-alive/uyku-uyanma/BIOS-koruma daemon'ını çalıştırır.
    Run {
        #[arg(long, default_value = "config.toml")]
        config: PathBuf,
        #[arg(long, default_value = "state.json")]
        state: PathBuf,
        /// Çalışma süresi (saniye; 0 = Ctrl+C gelene kadar süresiz)
        #[arg(long, default_value_t = 0)]
        duration_secs: u64,
        /// Durum satırı yazdırma aralığı (saniye)
        #[arg(long, default_value_t = 10)]
        status_interval_s: u64,
    },
    /// İzole BIOS Undervolt kurtarma komutu (0x37). Varsayılan --dry-run; yazmak için --confirm-bios-write gerekir.
    Undervolt {
        /// Hedef voltaj ofseti (mV, -250..=0; verilmezse config.toml recovery_offset_mv kullanılır)
        #[arg(long, allow_hyphen_values = true)]
        offset_mv: Option<i16>,
        /// Açık BIOS yazma onayı (verilmezse yalnızca dry-run çalışır)
        #[arg(long)]
        confirm_bios_write: bool,
        #[arg(long, default_value = "config.toml")]
        config: PathBuf,
    },
    /// Windows Service Control Manager (SCM) giriş noktası (sc.exe tarafından başlatılır).
    Service {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        state: Option<PathBuf>,
        #[arg(long)]
        log: Option<PathBuf>,
    },
}

#[derive(Serialize)]
struct OcEntry {
    oc_id: u16,
    label: &'static str,
    return_code: u32,
    raw_prefix_hex: String,
    decoded: String,
}

#[derive(Serialize)]
struct ProbeReport {
    elevated: bool,
    system: wmi_bios::SystemInfo,
    bios_guard: bios_guard::GuardReport,
    hpq_available: bool,
    hpq_note: Option<String>,
    system_design: Option<wmi_bios::SystemDesignData>,
    gpu_power: Option<wmi_bios::GpuPowerState>,
    power_data_hex: Option<String>,
    max_fan_active: Option<bool>,
    fan_types_hex: Option<String>,
    fan_levels: Option<(u8, u8)>,
    fan_table: Option<wmi_bios::FanTable>,
    sensors: sensors::SensorSnapshot,
    oc_monitor: Vec<OcEntry>,
    oc_controls: Vec<OcEntry>,
    curve_dry_run: fan_curve::FanEvalResult,
}

fn main() {
    let cli = Cli::parse();
    if !matches!(cli.command, Commands::Service { .. }) {
        let default_filter = if matches!(cli.command, Commands::Run { .. }) {
            "info"
        } else {
            "warn"
        };
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter)),
            )
            .try_init();
    }

    let res = match cli.command {
        Commands::Probe {
            config,
            state,
            watch,
            interval_ms,
            json,
        } => run_probe(&config, &state, watch, interval_ms, json),
        Commands::SetMode {
            mode,
            bios_fan_auto,
            config,
        } => run_set_mode(&config, &mode, bios_fan_auto),
        Commands::SetGpuPower {
            preset,
            ctgp,
            ppab,
            d_state,
            gps,
            config,
        } => run_set_gpu_power(&config, &preset, ctgp, ppab, d_state, gps),
        Commands::SetPowerGain { gain_w, config } => run_set_power_gain(&config, gain_w),
        Commands::SetBatteryDrain { drain_pct, config } => {
            run_set_battery_drain(&config, drain_pct)
        }
        Commands::SetFan {
            fan1,
            fan2,
            wait_ms,
            config,
        } => run_set_fan(&config, fan1, fan2, wait_ms),
        Commands::RestoreAuto {
            mode,
            wait_ms,
            config,
        } => run_restore_auto(&config, &mode, wait_ms),
        Commands::Run {
            config,
            state,
            duration_secs,
            status_interval_s,
        } => daemon::run_daemon(DaemonOptions {
            config_path: config,
            state_path: state,
            duration_secs,
            status_interval_s,
        }),
        Commands::Undervolt {
            offset_mv,
            confirm_bios_write,
            config,
        } => run_undervolt(&config, offset_mv, confirm_bios_write),
        Commands::Service { config, state, log } => {
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_path_buf()))
                .unwrap_or_else(|| PathBuf::from("."));
            service::run_windows_service(ServiceOptions {
                config_path: config.unwrap_or_else(|| exe_dir.join("config.toml")),
                state_path: state.unwrap_or_else(|| exe_dir.join("state.json")),
                log_path: log.unwrap_or_else(|| exe_dir.join("victus-ctl.log")),
            })
        }
    };
    if let Err(e) = res {
        eprintln!("HATA: {e}");
        std::process::exit(1);
    }
}

fn connect_for_write(
    config_path: &Path,
    allow_unverified_bios_recovery: bool,
) -> Result<(AppConfig, WmiClient, String), Box<dyn std::error::Error>> {
    let cfg = AppConfig::load(config_path)?;
    if !is_process_elevated() {
        return Err("WMI yazma komutu için Yönetici (Admin) PowerShell gerekir".into());
    }
    let wmi = WmiClient::connect()?;
    if !wmi.hpq_available() {
        let note = wmi
            .hpq_status_note()
            .unwrap_or("hpqBIntM örneği bulunamadı");
        return Err(format!("root\\WMI\\hpqBIntM erişilemedi: {note}").into());
    }
    let sys = wmi.read_system_info();
    let sd = wmi.get_system_design_data()?;
    let identity = CompatibilityIdentity {
        board_id: sys.product.clone(),
        thermal_policy: sd.thermal_policy,
        bios_version: sys.bios_version.clone(),
    };
    if allow_unverified_bios_recovery {
        if !sys
            .product
            .eq_ignore_ascii_case(&cfg.system.expected_board_id)
        {
            return Err(format!(
                "Anakart uyuşmazlığı: beklenen='{}', algılanan='{}' — güvenlik için yazma iptal edildi",
                cfg.system.expected_board_id, sys.product
            )
            .into());
        }
        if sd.thermal_policy != 1 {
            return Err(format!(
                "Beklenen Thermal Policy V1 yerine V{} döndü — güvenlik için yazma iptal edildi",
                sd.thermal_policy
            )
            .into());
        }
    } else {
        match evaluate_bios_compatibility(
            &cfg.system.expected_board_id,
            &cfg.system.verified_bios_versions,
            cfg.system.bios_policy,
            &identity,
        ) {
            WritePermission::Allowed => {}
            WritePermission::AllowedWithWarning(msg) => {
                eprintln!("UYARI: {msg}");
            }
            WritePermission::BlockedReadOnly(msg) => {
                return Err(msg.into());
            }
        }
    }
    Ok((cfg, wmi, sys.bios_version))
}

fn run_set_mode(
    config_path: &Path,
    mode_name: &str,
    bios_fan_auto: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mode = ThermalModeV1::from_name(mode_name)?;
    let (_cfg, wmi, _bios) = connect_for_write(config_path, false)?;
    let (payload, rep) = wmi.set_thermal_mode_v1(mode, bios_fan_auto)?;
    println!(
        "0x1A SetFanMode OK: mode={} (0x{:02X}) | bios_fan_auto={} | payload=[{}] | rc={} ({})",
        mode.label(),
        mode.as_v1_byte(),
        bios_fan_auto,
        hex_bytes(&payload, 4),
        rep.return_code,
        rep.return_code_label
    );
    Ok(())
}

fn run_set_gpu_power(
    config_path: &Path,
    preset: &str,
    ctgp: Option<bool>,
    ppab: Option<bool>,
    d_state: Option<u8>,
    gps: Option<u8>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (def_ctgp, def_ppab, def_d, def_gps) = match preset.trim().to_ascii_lowercase().as_str() {
        "max" => (true, true, 1u8, 87u8),
        "balanced" => (true, false, 1u8, 87u8),
        other => {
            return Err(format!("Geçersiz GPU preset: '{other}' (yalnızca: max, balanced)").into());
        }
    };
    let ctgp = ctgp.unwrap_or(def_ctgp);
    let ppab = ppab.unwrap_or(def_ppab);
    let d_state = d_state.unwrap_or(def_d);
    let gps = gps.unwrap_or(def_gps);

    let (_cfg, wmi, _bios) = connect_for_write(config_path, false)?;
    let before = wmi.get_gpu_power().ok();
    let (payload, rep) = wmi.set_gpu_power(ctgp, ppab, d_state, gps)?;
    let after = wmi.get_gpu_power().ok();

    if let Some(b) = before {
        println!(
            "0x21 Önce : cTGP={} | PPAB={} | D{} | GPS={}°C | raw=[{}]",
            b.ctgp,
            b.ppab,
            b.d_state,
            b.gps_temp_c,
            hex_bytes(&b.raw, 4)
        );
    }
    println!(
        "0x22 Yazım: payload=[{}] | rc={} ({})",
        hex_bytes(&payload, 4),
        rep.return_code,
        rep.return_code_label
    );
    if let Some(a) = after {
        println!(
            "0x21 Sonra: cTGP={} | PPAB={} | D{} | GPS={}°C | raw=[{}]",
            a.ctgp,
            a.ppab,
            a.d_state,
            a.gps_temp_c,
            hex_bytes(&a.raw, 4)
        );
    }
    Ok(())
}

fn run_set_power_gain(config_path: &Path, gain_w: u8) -> Result<(), Box<dyn std::error::Error>> {
    if gain_w > 15 {
        return Err(format!(
            "Smart Performance Gain={gain_w} W geçersiz (0..=15 W aralığında olmalıdır)"
        )
        .into());
    }
    let (_cfg, wmi, _bios) = connect_for_write(config_path, false)?;
    let before = wmi.get_power_data_decoded().ok();
    let (base, target, payload, rep) = wmi.set_smart_performance_gain(gain_w)?;
    thread::sleep(Duration::from_millis(300));
    let after = wmi.get_power_data_decoded().ok();

    if let Some(b) = before {
        println!(
            "0x2A Önce : concurrent_tdp={:?}W | pl4={:?}W | [{}]",
            b.concurrent_tdp_w,
            b.pl4_w,
            hex_bytes(&b.raw_prefix, 16)
        );
    }
    println!(
        "0x29 Yazım: base={base}W + gain={gain_w}W = {target}W | payload=[{}] | rc={} ({})",
        hex_bytes(&payload, 4),
        rep.return_code,
        rep.return_code_label
    );
    match after {
        Some(a) => {
            let matched = a.concurrent_tdp_w == Some(target);
            println!(
                "0x2A Sonra: concurrent_tdp={:?}W | pl4={:?}W | doğrulama={} | [{}]",
                a.concurrent_tdp_w,
                a.pl4_w,
                if matched { "EŞLEŞTİ" } else { "FARKLI!" },
                hex_bytes(&a.raw_prefix, 16)
            );
            if !matched {
                return Err(format!(
                    "0x2A geri okuma uyuşmadı: beklenen={target}W, okunan={:?}W",
                    a.concurrent_tdp_w
                )
                .into());
            }
        }
        None => {
            return Err("0x2A geri okuma başarısız".into());
        }
    }
    Ok(())
}

fn run_set_battery_drain(
    config_path: &Path,
    drain_pct: u8,
) -> Result<(), Box<dyn std::error::Error>> {
    if !(10..=40).contains(&drain_pct) {
        return Err(format!(
            "max_battery_drain_pct={drain_pct} geçersiz (10..=40 aralığında olmalıdır)"
        )
        .into());
    }
    let cfg = AppConfig::load(config_path)?;
    let requested_floor = 100u8.saturating_sub(drain_pct);
    let configured_floor = cfg.battery_floor_percent();
    let bat = read_battery_status(drain_pct);
    let would_throttle = bat.on_ac && bat.percent.map(|p| p < requested_floor).unwrap_or(false);

    println!("Maximum Battery Drain (8C99 üzerinde SAF YAZILIMSAL eşik — WMI komutu YOK):");
    println!("  İstenen eşik  : max_drain={drain_pct}% -> taban pil=%{requested_floor}");
    println!(
        "  config.toml   : max_drain={}% -> taban pil=%{configured_floor}",
        cfg.power.max_battery_drain_pct
    );
    println!(
        "  Canlı durum   : {} | pil={} | şu an kısma tetiklenir mi={}",
        if bat.on_ac { "AC" } else { "Pil (DC)" },
        bat.percent
            .map(|p| format!("%{p}"))
            .unwrap_or_else(|| "bilinmiyor".into()),
        if would_throttle { "EVET" } else { "HAYIR" }
    );
    Ok(())
}

fn run_set_fan(
    config_path: &Path,
    fan1: u8,
    fan2: Option<u8>,
    wait_ms: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    // Load config and validate fan levels locally BEFORE opening WMI or requiring Admin.
    let cfg = AppConfig::load(config_path)?;
    let resolved_fan2 = match fan2 {
        Some(f2) => f2,
        None if fan1 == 0 => 0,
        None => fan1.saturating_add(cfg.fan.gpu_coupled_offset),
    };
    let max_fan1 = cfg.fan.max_level;
    let max_fan2 = cfg.max_fan2_level();
    validate_fan_level("fan1", fan1, max_fan1, HW_MAX_FAN1_LEVEL)?;
    validate_fan_level("fan2", resolved_fan2, max_fan2, HW_MAX_FAN2_LEVEL)?;

    let (_cfg, wmi, _bios) = connect_for_write(config_path, false)?;
    let before = wmi.get_fan_levels().ok();
    let rep = wmi.set_fan_levels(fan1, resolved_fan2, max_fan1, max_fan2)?;
    if wait_ms > 0 {
        thread::sleep(Duration::from_millis(wait_ms));
    }
    let after = wmi.get_fan_levels().ok();

    if let Some((b1, b2)) = before {
        println!(
            "0x2D Önce : Fan1={b1} ({} RPM) | Fan2={b2} ({} RPM) | fark={:+}",
            b1 as u32 * 100,
            b2 as u32 * 100,
            b2 as i32 - b1 as i32
        );
    }
    println!(
        "0x2E Yazım: Fan1={fan1} ({} RPM) | Fan2={resolved_fan2} ({} RPM) | mod={} | rc={} ({})",
        fan1 as u32 * 100,
        resolved_fan2 as u32 * 100,
        if fan2.is_some() {
            "explicit"
        } else {
            "coupled"
        },
        rep.return_code,
        rep.return_code_label
    );
    if let Some((a1, a2)) = after {
        let delta = a2 as i32 - a1 as i32;
        println!(
            "0x2D Sonra: Fan1={a1} ({} RPM) | Fan2={a2} ({} RPM) | fark={delta:+}",
            a1 as u32 * 100,
            a2 as u32 * 100
        );
    }
    Ok(())
}

fn run_restore_auto(
    config_path: &Path,
    mode_name: &str,
    wait_ms: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let mode = ThermalModeV1::from_name(mode_name)?;
    let (cfg, wmi, _bios) = connect_for_write(config_path, true)?;
    let current_f1 = wmi.get_fan_levels().ok().map(|(f1, _)| f1).unwrap_or(0);
    let max_fan1 = cfg.fan.max_level;
    let max_fan2 = cfg.max_fan2_level();
    let park1 = current_f1
        .max(cfg.fan.safe_exit_park_level)
        .clamp(cfg.fan.min_active_level, max_fan1);
    let park2 = apply_coupled_offset(park1, cfg.fan.gpu_coupled_offset).min(max_fan2);
    let (payload, rep) = wmi.restore_bios_auto_with_park(mode, park1, park2, max_fan1, max_fan2)?;
    if wait_ms > 0 {
        thread::sleep(Duration::from_millis(wait_ms));
    }
    let max_fan = wmi.get_max_fan().ok();
    let levels = wmi.get_fan_levels().ok();
    println!(
        "restore-auto OK: 0x27=0, park={park1}00/{park2}00 RPM, 0x1A=[{}] ({}, bios_auto=true) | rc={} ({})",
        hex_bytes(&payload, 4),
        mode.label(),
        rep.return_code,
        rep.return_code_label
    );
    println!(
        "  0x26 MaxFan   : {}",
        max_fan
            .map(|b| if b { "AÇIK" } else { "KAPALI" })
            .unwrap_or("okunamadı")
    );
    if let Some((f1, f2)) = levels {
        println!(
            "  0x2D FanLevels: Fan1={f1} ({} RPM) | Fan2={f2} ({} RPM) | fark={:+}",
            f1 as u32 * 100,
            f2 as u32 * 100,
            f2 as i32 - f1 as i32
        );
    }
    Ok(())
}

fn run_undervolt(
    config_path: &Path,
    offset_mv_arg: Option<i16>,
    confirm_bios_write: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let cfg = AppConfig::load(config_path)?;
    let target_mv = offset_mv_arg.unwrap_or(cfg.undervolt.recovery_offset_mv);
    // Validate bounds and build exact 128-byte payload locally BEFORE opening WMI or Admin check.
    let payload = build_undervolt_payload(target_mv)?;

    let (cfg, wmi, current_bios) = connect_for_write(config_path, !confirm_bios_write)?;
    let bios_verified = is_bios_verified(&cfg.system.verified_bios_versions, &current_bios);
    let cap = wmi.get_bios_oc_monitor(0)?;
    let cap_flag = cap.data.get(2).copied().unwrap_or(0);
    let current = wmi.get_bios_oc_control(3)?;
    let decoded_before = if current.return_code == 0 {
        decode_voltage_offset(&current.data)
    } else {
        None
    };

    println!("========================================================================");
    println!(" victus-ctl undervolt — İZOLE BIOS KURTARMA (0x20008 / 0x37, ID=3)");
    println!("========================================================================");
    println!(
        "  BIOS Durumu   : {current_bios} | policy={:?} | allowlist={}",
        cfg.system.bios_policy,
        if bios_verified { "EVET" } else { "HAYIR!" }
    );
    if !bios_verified {
        println!(
            "  [UYARI] '{current_bios}' doğrulanmış BIOS listesinde ({:?}) değil!",
            cfg.system.verified_bios_versions
        );
    }
    println!(
        "  0x35 Yetenek  : rc={} ({}) | data[2]={}",
        cap.return_code, cap.return_code_label, cap_flag
    );
    match decoded_before {
        Some(v) => println!(
            "  0x36 Önce     : sign={} active={} mV (min={} mV, max=+{} mV) | [{}]",
            v.sign_byte,
            v.active_mv,
            v.min_possible_mv,
            v.max_possible_mv,
            hex_bytes(&current.data, 12)
        ),
        None => println!(
            "  0x36 Önce     : rc={} ({}) | [{}]",
            current.return_code,
            current.return_code_label,
            hex_bytes(&current.data, 12)
        ),
    }
    println!(
        "  Hedef Ofset   : {target_mv} mV | 0x37 payload[0..8] = [{}]",
        hex_bytes(&payload, 8)
    );

    if !confirm_bios_write {
        println!(
            "\n  [DRY-RUN] --confirm-bios-write verilmediği için BIOS'a HİÇBİR ŞEY YAZILMADI."
        );
        println!("  Gerçek yazım için (BIOS güncellemesi undervolt'u sıfırladıysa):");
        println!("    victus-ctl.exe undervolt --offset-mv {target_mv} --confirm-bios-write");
        println!("========================================================================");
        return Ok(());
    }
    if !bios_verified && cfg.system.bios_policy == BiosPolicy::Strict {
        return Err(format!(
            "BIOS '{current_bios}' doğrulanmış listede değil ve bios_policy='strict' aktif — 0x37 yazma engellendi"
        )
        .into());
    }

    let (_written, rep) = wmi.set_bios_voltage_offset(target_mv)?;
    thread::sleep(Duration::from_millis(300));
    let after = wmi.get_bios_oc_control(3)?;
    let decoded_after = if after.return_code == 0 {
        decode_voltage_offset(&after.data)
    } else {
        None
    };

    println!(
        "\n  0x37 Yazım    : rc={} ({})",
        rep.return_code, rep.return_code_label
    );
    match decoded_after {
        Some(v) => {
            let matched = v.active_mv == target_mv as i32;
            println!(
                "  0x36 Sonra    : sign={} active={} mV | doğrulama={} | [{}]",
                v.sign_byte,
                v.active_mv,
                if matched { "EŞLEŞTİ" } else { "FARKLI!" },
                hex_bytes(&after.data, 12)
            );
            log_windows_event(
                EventLevel::Info,
                1002,
                &format!(
                    "victus-ctl undervolt uygulandı: {target_mv} mV (readback={} mV)",
                    v.active_mv
                ),
            );
            if !matched {
                return Err(format!(
                    "0x36 geri okuma uyuşmadı: beklenen={target_mv} mV, okunan={} mV",
                    v.active_mv
                )
                .into());
            }
        }
        None => {
            return Err("0x37 yazıldı fakat 0x36 geri okuma başarısız oldu".into());
        }
    }
    println!("========================================================================");
    Ok(())
}

fn run_probe(
    config_path: &Path,
    state_path: &Path,
    watch: bool,
    interval_ms: u64,
    as_json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let cfg = AppConfig::load(config_path)?;
    let elevated = is_process_elevated();
    let wmi = WmiClient::connect()?;
    let mut hub = SensorHub::new();

    if watch {
        return run_watch(&cfg, state_path, elevated, &wmi, &mut hub, interval_ms);
    }

    let sys = wmi.read_system_info();
    let guard = bios_guard::check_readonly(
        state_path,
        &cfg.system.expected_board_id,
        &cfg.system.verified_bios_versions,
        &sys.product,
        &sys.bios_version,
    );
    let hpq_available = wmi.hpq_available();
    let hpq_note = wmi.hpq_status_note().map(str::to_string);

    let system_design = if hpq_available {
        wmi.get_system_design_data().ok()
    } else {
        None
    };
    let gpu_power = if hpq_available {
        wmi.get_gpu_power().ok()
    } else {
        None
    };
    let power_data_hex = if hpq_available {
        wmi.get_power_data_decoded().ok().map(|pd| {
            let tdp = pd
                .concurrent_tdp_w
                .map(|w| format!("{w}W"))
                .unwrap_or_else(|| "unchanged".into());
            let pl4 = pd
                .pl4_w
                .map(|w| format!("{w}W"))
                .unwrap_or_else(|| "unchanged/MSR".into());
            format!(
                "rc={} ({}) | concurrent_tdp={} | pl4={} | [{}]",
                pd.return_code,
                pd.return_code_label,
                tdp,
                pl4,
                hex_bytes(&pd.raw_prefix, 16)
            )
        })
    } else {
        None
    };
    let max_fan_active = if hpq_available {
        wmi.get_max_fan().ok()
    } else {
        None
    };
    let fan_types_hex = if hpq_available {
        wmi.get_fan_types()
            .ok()
            .map(|r| format!("rc={} [{}]", r.return_code, hex_bytes(&r.data, 12)))
    } else {
        None
    };
    let fan_levels = if hpq_available {
        wmi.get_fan_levels().ok()
    } else {
        None
    };
    let fan_table = if hpq_available {
        wmi.get_fan_table().ok()
    } else {
        None
    };

    let mut oc_monitor = Vec::new();
    let mut oc_controls = Vec::new();
    if hpq_available {
        for (id, label) in [
            (0u16, "Capability/CoreRatio"),
            (2u16, "P-Core Count"),
            (3u16, "E-Core Count"),
            (4u16, "ThermalThrottling"),
        ] {
            if let Ok(r) = wmi.get_bios_oc_monitor(id) {
                let decoded = if r.return_code == 0 {
                    format!("data[2]={}", r.data.get(2).copied().unwrap_or(0))
                } else {
                    r.return_code_label.clone()
                };
                oc_monitor.push(OcEntry {
                    oc_id: id,
                    label,
                    return_code: r.return_code,
                    raw_prefix_hex: hex_bytes(&r.data, 12),
                    decoded,
                });
            }
        }

        for id in 0u16..=15u16 {
            if let Ok(r) = wmi.get_bios_oc_control(id) {
                let label = oc_control_label(id);
                let decoded = decode_oc_entry(id, r.return_code, &r.return_code_label, &r.data);
                oc_controls.push(OcEntry {
                    oc_id: id,
                    label,
                    return_code: r.return_code,
                    raw_prefix_hex: hex_bytes(&r.data, 16),
                    decoded,
                });
            }
        }
    }

    let sensors = hub.sample(
        Some(&wmi),
        cfg.power.max_battery_drain_pct,
        cfg.sensors.fallback_on_error,
    );
    let degraded_floor = if sensors.cpu_sensor_degraded
        && cfg.sensors.fallback_on_error
        && cfg.sensors.degraded_cpu_behavior == DegradedCpuBehavior::SafeFloor
    {
        Some(cfg.sensors.degraded_cpu_floor_level)
    } else {
        None
    };
    let curve_dry_run = FanControllerState::evaluate_dry_run(
        &cfg.fan,
        sensors.temps.cpu_package_c,
        sensors.temps.gpu_c,
        sensors.temps.chassis_ir_c,
        degraded_floor,
    );

    let report = ProbeReport {
        elevated,
        system: sys,
        bios_guard: guard,
        hpq_available,
        hpq_note,
        system_design,
        gpu_power,
        power_data_hex,
        max_fan_active,
        fan_types_hex,
        fan_levels,
        fan_table,
        sensors,
        oc_monitor,
        oc_controls,
        curve_dry_run,
    };

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_report(&report, &cfg);
    }
    Ok(())
}

fn run_watch(
    cfg: &AppConfig,
    state_path: &Path,
    elevated: bool,
    wmi: &WmiClient,
    hub: &mut SensorHub,
    interval_ms: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let sys = wmi.read_system_info();
    let guard = bios_guard::check_readonly(
        state_path,
        &cfg.system.expected_board_id,
        &cfg.system.verified_bios_versions,
        &sys.product,
        &sys.bios_version,
    );

    let running = Arc::new(AtomicBool::new(true));
    let r = running.clone();
    ctrlc::set_handler(move || {
        r.store(false, Ordering::SeqCst);
    })?;

    println!("=== victus-ctl probe --watch (SALT OKUNUR | BIOS'a yazılmaz | Çıkış: Ctrl+C) ===");
    println!(
        "Board: {} | BIOS: {} | Admin: {} | WMI hpqBIntM: {} | Guard: {}",
        sys.product,
        sys.bios_version,
        if elevated { "EVET" } else { "HAYIR" },
        if wmi.hpq_available() {
            "OK"
        } else {
            "ERİŞİLEMEDİ"
        },
        guard.bios_status
    );
    println!(
        "Eğri: dual_fan={:?} (offset +{}), lambda_up={}, lambda_down={}, hysteresis=+-{} C",
        cfg.fan.dual_fan_mode,
        cfg.fan.gpu_coupled_offset,
        cfg.fan.lambda_up,
        cfg.fan.lambda_down,
        cfg.fan.hysteresis_c
    );
    println!(
        "{:<10} {:>7} {:>7} {:>12} {:>6} {:>4} {:>4} {:>4} {:>4} {:>11} {:>7} {:>13}",
        "TS",
        "CPU°C",
        "EWMA°C",
        "GPU°C/L%/W",
        "ACPI°",
        "IR°",
        "Amb°",
        "PCH°",
        "VR°",
        "FAN1/FAN2",
        "AC/BAT",
        "DRY_TGT(1/2)"
    );
    println!("{}", "-".repeat(108));

    let mut fan_state = FanControllerState::new();
    let interval = Duration::from_millis(interval_ms.max(250));

    while running.load(Ordering::SeqCst) {
        let snap = hub.sample(
            Some(wmi),
            cfg.power.max_battery_drain_pct,
            cfg.sensors.fallback_on_error,
        );
        let ir = snap
            .wmi_sensors
            .iter()
            .find(|s| s.index == 0)
            .and_then(|s| s.temp_c);
        let amb = snap
            .wmi_sensors
            .iter()
            .find(|s| s.index == 1)
            .and_then(|s| s.temp_c);
        let pch = snap
            .wmi_sensors
            .iter()
            .find(|s| s.index == 2)
            .and_then(|s| s.temp_c);
        let vr = snap
            .wmi_sensors
            .iter()
            .find(|s| s.index == 3)
            .and_then(|s| s.temp_c);
        let acpi = snap.acpi_zones.first().map(|z| z.temp_c);
        let gpu_temp = snap.gpu.as_ref().map(|g| g.temp_c);
        let fans = if wmi.hpq_available() {
            wmi.get_fan_levels().ok()
        } else {
            None
        };

        let degraded_floor = if snap.cpu_sensor_degraded
            && cfg.sensors.fallback_on_error
            && cfg.sensors.degraded_cpu_behavior == DegradedCpuBehavior::SafeFloor
        {
            Some(cfg.sensors.degraded_cpu_floor_level)
        } else {
            None
        };
        let eval = fan_state.step(
            &cfg.fan,
            snap.temps.cpu_package_c,
            gpu_temp,
            ir.map(|x| x as f64),
            degraded_floor,
        );

        let ts = unix_hms();
        let cpu_s = match snap.temps.cpu_package_c {
            Some(t) => format!("{t:.0}"),
            None => "DEG".into(),
        };
        let ewma_s = eval
            .ewma_cpu_c
            .map(|t| format!("{t:.1}"))
            .unwrap_or_else(|| "N/A".into());
        let gpu_s = match snap.gpu.as_ref() {
            Some(g) => format!(
                "{:.0}/{}/{}",
                g.temp_c,
                g.utilization_pct
                    .map(|u| format!("{u}%"))
                    .unwrap_or_else(|| "-".into()),
                g.power_w
                    .map(|w| format!("{w:.0}W"))
                    .unwrap_or_else(|| "-".into())
            ),
            None => "N/A".into(),
        };
        let acpi_s = acpi
            .map(|t| format!("{t:.1}"))
            .unwrap_or_else(|| "N/A".into());
        let fmt_u8 = |v: Option<u8>| v.map(|x| x.to_string()).unwrap_or_else(|| "-".into());
        let fan_s = fans
            .map(|(f1, f2)| format!("{}00/{}00", f1, f2))
            .unwrap_or_else(|| "N/A".into());
        let bat_s = format!(
            "{}/{}",
            if snap.battery.on_ac { "AC" } else { "DC" },
            snap.battery
                .percent
                .map(|p| format!("{p}%"))
                .unwrap_or_else(|| "-".into())
        );
        let tgt_s = format!(
            "{}00/{}00({})",
            eval.target_fan1_level, eval.target_fan2_level, eval.driving_source
        );

        println!(
            "{:<10} {:>7} {:>7} {:>12} {:>6} {:>4} {:>4} {:>4} {:>4} {:>11} {:>7} {:>13}",
            ts,
            cpu_s,
            ewma_s,
            gpu_s,
            acpi_s,
            fmt_u8(ir),
            fmt_u8(amb),
            fmt_u8(pch),
            fmt_u8(vr),
            fan_s,
            bat_s,
            tgt_s
        );

        thread::sleep(interval);
    }

    println!("\nÇıkış yapıldı (hiçbir BIOS/WMI yazma işlemi yapılmadı).");
    Ok(())
}

fn print_report(r: &ProbeReport, cfg: &AppConfig) {
    println!("========================================================================");
    println!(" victus-ctl probe — SALT OKUNUR DONANIM RAPORU (BIOS'a yazma YOK)");
    println!("========================================================================");

    println!("\n[1] SİSTEM VE YETKİ");
    println!(
        "  Yönetici (Admin)  : {}",
        if r.elevated {
            "EVET"
        } else {
            "HAYIR (WMI hpqBIntM ve PawnIO için Admin gerekir)"
        }
    );
    println!(
        "  Anakart           : {} {} (Rev {}) [beklenen: {}, eşleşme: {}]",
        r.system.manufacturer,
        r.system.product,
        r.system.board_version,
        r.bios_guard.expected_board_id,
        if r.bios_guard.board_matches {
            "EVET"
        } else {
            "HAYIR!"
        }
    );
    println!(
        "  BIOS              : {} {} ({}) — {}",
        r.system.bios_manufacturer,
        r.system.bios_version,
        r.system.bios_release_date,
        r.bios_guard.bios_status
    );
    println!(
        "  BIOS Allowlist    : policy={:?} | doğrulandı={} | liste={:?}",
        cfg.system.bios_policy,
        if r.bios_guard.bios_in_verified_list {
            "EVET"
        } else {
            "HAYIR!"
        },
        cfg.system.verified_bios_versions
    );
    println!("  CPU               : {}", r.system.cpu_name);
    println!(
        "  Güç / Pil         : {} | Pil: {} | Max Drain Config: {}% (taban eşik: {}%)",
        if r.sensors.battery.on_ac {
            "AC"
        } else {
            "Pil (DC)"
        },
        r.sensors
            .battery
            .percent
            .map(|p| format!("{p}%"))
            .unwrap_or_else(|| "bilinmiyor".into()),
        cfg.power.max_battery_drain_pct,
        cfg.battery_floor_percent()
    );

    println!("\n[2] WMI BIOS (root\\WMI\\hpqBIntM)");
    if !r.hpq_available {
        println!(
            "  DURUM: ERİŞİLEMEDİ — {}",
            r.hpq_note.as_deref().unwrap_or("bilinmeyen hata")
        );
    } else {
        println!("  DURUM: ERİŞİLEBİLİR (VT_UI4 aktif)");
        if let Some(ref sd) = r.system_design {
            println!(
                "  0x28 SystemDesign : policy=V{} | sw_fan={} | 2byte_pl4={} | def_pl4={}W | bios_oc={} | def_conc_tdp={}W | gpu_mask=0x{:02X}",
                sd.thermal_policy,
                sd.sw_fan_control,
                sd.two_byte_pl4,
                sd.default_pl4,
                sd.bios_oc_bit,
                sd.default_concurrent_tdp,
                sd.gpu_modes_mask
            );
            println!(
                "                      raw[0..16] = {}",
                hex_bytes(&sd.raw_prefix, 16)
            );
        }
        if let Some(ref gp) = r.gpu_power {
            println!(
                "  0x21 GpuPower     : cTGP={} | PPAB={} | D{} | GPS={}°C | raw=[{}]",
                gp.ctgp,
                gp.ppab,
                gp.d_state,
                gp.gps_temp_c,
                hex_bytes(&gp.raw, 4)
            );
        }
        if let Some(ref pd) = r.power_data_hex {
            println!("  0x2A PowerData    : {pd}");
        }
        println!(
            "  0x26 MaxFan       : {}",
            r.max_fan_active
                .map(|b| if b { "AÇIK" } else { "KAPALI" })
                .unwrap_or("okunamadı")
        );
        if let Some(ref ft) = r.fan_types_hex {
            println!("  0x2C FanTypes     : {ft}");
        }
        if let Some((f1, f2)) = r.fan_levels {
            println!(
                "  0x2D FanLevels    : Fan1={} ({} RPM) | Fan2={} ({} RPM) | fark={:+}",
                f1,
                f1 as u32 * 100,
                f2,
                f2 as u32 * 100,
                f2 as i32 - f1 as i32
            );
        }
        if let Some(ref tab) = r.fan_table {
            println!(
                "  0x2F FanTable     : fan_count={} | entries={} | raw=[{}]",
                tab.fan_count,
                tab.entry_count,
                hex_bytes(&tab.raw_prefix, 32)
            );
            for (idx, e) in tab.entries.iter().enumerate() {
                println!(
                    "     #{idx:02}: Fan1={:>2} ({:>4} RPM) | Fan2={:>2} ({:>4} RPM) | delta={:+2} | noise={} dB",
                    e.fan1_level,
                    e.fan1_level as u32 * 100,
                    e.fan2_level,
                    e.fan2_level as u32 * 100,
                    e.fan2_level as i32 - e.fan1_level as i32,
                    e.noise_db
                );
            }
        }
    }

    println!("\n[3] SICAKLIK SENSÖR KIYASLAMASI");
    println!(
        "  PawnIO Durumu     : kurulu={} | >=2.1.0={} | modül={} | {}",
        r.sensors
            .pawnio
            .installed_version
            .as_deref()
            .unwrap_or("HAYIR"),
        r.sensors.pawnio.meets_min_version_2_1_0,
        r.sensors.pawnio.module_loaded,
        r.sensors.pawnio.status_message
    );
    if let Some(ref pr) = r.sensors.pawnio.reading {
        println!(
            "  PawnIO CPU Die    : {:.0} °C (TjMax={}°C, throttle={})",
            pr.cpu_package_temp_c,
            pr.tj_max_c,
            pr.throttle_reason.as_deref().unwrap_or("yok")
        );
    }
    println!(
        "  CPU Package Kaynak: {} -> {}",
        r.sensors.cpu_source_label,
        r.sensors
            .temps
            .cpu_package_c
            .map(|t| format!("{t:.1} °C"))
            .unwrap_or_else(|| "N/A (Degraded Mode)".into())
    );
    if let Some(ref g) = r.sensors.gpu {
        println!(
            "  NVML GPU          : {} -> {:.0} °C | yük={} | güç={}",
            g.name,
            g.temp_c,
            g.utilization_pct
                .map(|u| format!("{u}%"))
                .unwrap_or_else(|| "N/A".into()),
            g.power_w
                .map(|w| format!("{w:.1} W"))
                .unwrap_or_else(|| "N/A".into())
        );
    } else if let Some(ref e) = r.sensors.gpu_error {
        println!("  NVML GPU          : HATA ({e})");
    }
    if !r.sensors.wmi_sensors.is_empty() {
        println!("  WMI 0x23 (0..=7)  :");
        for s in &r.sensors.wmi_sensors {
            let val = s
                .temp_c
                .map(|t| format!("{t} °C"))
                .unwrap_or_else(|| format!("N/A (rc={})", s.return_code));
            println!("     [{}] {:<14}: {}", s.index, s.name, val);
        }
    }
    if !r.sensors.acpi_zones.is_empty() {
        println!("  ACPI ThermalZone  :");
        for z in &r.sensors.acpi_zones {
            let note = if z.looks_stuck_27_9 {
                "  <-- SABİT ~27.9°C UYARISI!"
            } else {
                ""
            };
            println!("     {}: {:.1} °C{note}", z.instance_name, z.temp_c);
        }
    } else if let Some(ref e) = r.sensors.acpi_error {
        println!("  ACPI ThermalZone  : okunamadı ({e})");
    }

    println!("\n[4] BIOS UNDERVOLT / OC (0x20008 / 0x35 ve 0x36 — SALT OKUNUR)");
    if r.oc_monitor.is_empty() && r.oc_controls.is_empty() {
        println!("  (WMI hpqBIntM erişimi yok — Admin PowerShell'de çalıştırın)");
    } else {
        println!("  -- 0x35 Monitor/Yetenek --");
        for e in &r.oc_monitor {
            println!(
                "     ID={:<2} {:<22} rc={:<2} | {} | [{}]",
                e.oc_id, e.label, e.return_code, e.decoded, e.raw_prefix_hex
            );
        }
        println!("  -- 0x36 Control Değerleri (ID 0..=15) --");
        for e in &r.oc_controls {
            println!(
                "     ID={:<2} {:<24} rc={:<2} | {} | [{}]",
                e.oc_id, e.label, e.return_code, e.decoded, e.raw_prefix_hex
            );
        }
    }

    println!("\n[5] FAN EĞRİSİ DRY-RUN HESAPLAMASI (BIOS'a YAZILMADI)");
    println!(
        "  Mod: {:?} | CPU→{:?} | GPU→{:?} | IR→{:?}",
        r.curve_dry_run.dual_fan_mode,
        r.curve_dry_run.cpu_level,
        r.curve_dry_run.gpu_level,
        r.curve_dry_run.ir_level
    );
    println!(
        "  Hedef: Fan1={} ({} RPM) | Fan2={} ({} RPM) | Kaynak: {} | Fallback: {}",
        r.curve_dry_run.target_fan1_level,
        r.curve_dry_run.target_fan1_level as u32 * 100,
        r.curve_dry_run.target_fan2_level,
        r.curve_dry_run.target_fan2_level as u32 * 100,
        r.curve_dry_run.driving_source,
        r.curve_dry_run.used_safety_fallback
    );
    println!("========================================================================");
}

fn oc_control_label(id: u16) -> &'static str {
    match id {
        0 => "PROCESSOR_CORE_RATIO",
        1 => "PROCESSOR_CACHE_RATIO",
        2 => "RESERVED/UNKNOWN_2",
        3 => "VOLTAGE_OFFSET(Core)",
        4 => "P_CORE_DEFAULT",
        5 => "P_CORE_ACTIVE",
        6 => "P_CORE_MIN",
        7 => "P_CORE_MAX",
        9 => "E_CORE_DEFAULT",
        10 => "E_CORE_ACTIVE",
        11 => "E_CORE_MIN",
        12 => "E_CORE_MAX",
        13 => "LOAD_LINE",
        15 => "ICC_MAX",
        _ => "EXTRA/PROBE",
    }
}

fn decode_oc_entry(id: u16, rc: u32, rc_label: &str, data: &[u8]) -> String {
    if rc != 0 {
        return rc_label.to_string();
    }
    match id {
        0 | 1 if data.len() >= 6 => {
            format!(
                "def={} act={} min={} max={}",
                data[2], data[3], data[4], data[5]
            )
        }
        3 => match decode_voltage_offset(data) {
            Some(v) => format!(
                "sign={} active={} mV (min={} mV, max=+{} mV)",
                v.sign_byte, v.active_mv, v.min_possible_mv, v.max_possible_mv
            ),
            None => "veri kısa".into(),
        },
        13 if data.len() >= 3 => format!("load_line={}", data[2]),
        15 if data.len() >= 4 => {
            let amp = u16::from_le_bytes([data[2], data[3]]);
            format!("icc_max={amp} A")
        }
        _ => "OK (ham baytları inceleyin)".into(),
    }
}

fn unix_hms() -> String {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:02}:{:02}:{:02}", st.wHour, st.wMinute, st.wSecond)
}
