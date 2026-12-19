use crate::bios_guard::{
    self, current_utc_rfc3339_approx, log_windows_event, EventLevel, StateFile,
};
use crate::config::AppConfig;
use crate::fan_curve::{apply_coupled_offset, FanControllerState};
use crate::sensors::SensorHub;
use crate::wmi_bios::{
    decode_voltage_offset, hex_bytes, is_process_elevated, ThermalModeV1, WmiClient,
};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Power::{
    PowerRegisterSuspendResumeNotification, PowerUnregisterSuspendResumeNotification,
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
};

const EVENT_ID_STARTED_OR_RESUMED: u32 = 1001;
const EVENT_ID_BIOS_CHANGED: u32 = 2001;
const EVENT_ID_WMI_SAFE_FALLBACK: u32 = 2002;
const EVENT_ID_WATCHDOG_EMERGENCY: u32 = 3001;

const BATTERY_RELEASE_MARGIN_PCT: u8 = 3;
const IR_PPAB_TRIGGER_C: f64 = 55.0;
const WATCHDOG_STALE_HEARTBEAT_S: u64 = 15;
const WATCHDOG_RECOVERY_MARGIN_C: f64 = 8.0;
const WATCHDOG_STALL_MIN_TEMP_C: f64 = 70.0;
const WATCHDOG_STALL_MIN_CMD_LEVEL: u8 = 25;
const WALL_CLOCK_WAKE_JUMP_S: i64 = 15;
const SLEEP_SLICE_MS: u64 = 250;

pub struct DaemonOptions {
    pub config_path: PathBuf,
    pub state_path: PathBuf,
    pub duration_secs: u64,
    pub status_interval_s: u64,
}

pub struct DaemonControl {
    pub running: Arc<AtomicBool>,
    pub external_resume: Arc<AtomicBool>,
    pub register_ctrlc: bool,
    pub startup_retry_secs: u64,
    pub on_ready: Option<Box<dyn FnOnce() + Send>>,
}

impl DaemonControl {
    pub fn cli_default() -> Self {
        Self {
            running: Arc::new(AtomicBool::new(true)),
            external_resume: Arc::new(AtomicBool::new(false)),
            register_ctrlc: true,
            startup_retry_secs: 0,
            on_ready: None,
        }
    }
}

#[derive(Debug, Clone)]
struct WatchdogSnapshot {
    last_heartbeat: Instant,
    cpu_temp_c: Option<f64>,
    gpu_temp_c: Option<f64>,
    actual_fans: Option<(u8, u8)>,
    commanded_fans: Option<(u8, u8)>,
    sensors_ever_ok: bool,
}

impl WatchdogSnapshot {
    fn new() -> Self {
        Self {
            last_heartbeat: Instant::now(),
            cpu_temp_c: None,
            gpu_temp_c: None,
            actual_fans: None,
            commanded_fans: None,
            sensors_ever_ok: false,
        }
    }
}

struct SuspendResumeGuard {
    handle: *mut c_void,
    _params: Box<DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS>,
    flag: Box<AtomicBool>,
}

unsafe extern "system" fn suspend_resume_callback(
    context: *const c_void,
    event_type: u32,
    _setting: *const c_void,
) -> u32 {
    if (event_type == PBT_APMRESUMEAUTOMATIC || event_type == PBT_APMRESUMESUSPEND)
        && !context.is_null()
    {
        let flag = &*(context as *const AtomicBool);
        flag.store(true, Ordering::SeqCst);
    }
    0
}

impl SuspendResumeGuard {
    fn register() -> Result<Self, String> {
        let flag = Box::new(AtomicBool::new(false));
        let flag_ptr = (&*flag as *const AtomicBool).cast::<c_void>() as *mut c_void;
        let mut params = Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(suspend_resume_callback),
            Context: flag_ptr,
        });
        let mut handle: *mut c_void = std::ptr::null_mut();
        let params_ptr = (&mut *params as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS).cast::<c_void>();
        let err = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                HANDLE(params_ptr),
                &mut handle,
            )
        };
        if err.0 != 0 || handle.is_null() {
            return Err(format!(
                "PowerRegisterSuspendResumeNotification başarısız (Win32={})",
                err.0
            ));
        }
        Ok(Self {
            handle,
            _params: params,
            flag,
        })
    }

    fn take_resumed(&self) -> bool {
        self.flag.swap(false, Ordering::SeqCst)
    }
}

impl Drop for SuspendResumeGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ =
                    PowerUnregisterSuspendResumeNotification(HPOWERNOTIFY(self.handle as isize));
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Pure hysteresis logic for AC Maximum Battery Drain software floor.
/// On AC: engages below `floor_pct`, releases at `>= floor_pct + BATTERY_RELEASE_MARGIN_PCT`.
/// On DC (battery): always returns `false` (DC profile already forces 0 W gain).
pub fn battery_drain_next_state(
    currently_active: bool,
    on_ac: bool,
    battery_pct: Option<u8>,
    floor_pct: u8,
) -> bool {
    if !on_ac {
        return false;
    }
    let Some(pct) = battery_pct else {
        return currently_active;
    };
    if currently_active {
        pct < floor_pct.saturating_add(BATTERY_RELEASE_MARGIN_PCT)
    } else {
        pct < floor_pct
    }
}

/// Pure hysteresis logic for IR chassis overheat PPAB protection (0x22 byte[1]).
/// On AC: triggers at `>= 55°C`, releases at `<= 55°C - ir_hysteresis_c`.
/// On DC: always returns `false` (DC profile already disables PPAB).
pub fn ir_ppab_next_state(
    currently_throttled: bool,
    on_ac: bool,
    ir_temp_c: Option<f64>,
    ir_hysteresis_c: f64,
) -> bool {
    if !on_ac {
        return false;
    }
    let Some(ir) = ir_temp_c else {
        return currently_throttled;
    };
    if currently_throttled {
        ir > IR_PPAB_TRIGGER_C - ir_hysteresis_c
    } else {
        ir >= IR_PPAB_TRIGGER_C
    }
}

fn interruptible_sleep(running: &AtomicBool, total: Duration) {
    let start = Instant::now();
    while running.load(Ordering::SeqCst) {
        let elapsed = start.elapsed();
        if elapsed >= total {
            break;
        }
        let rem = total - elapsed;
        thread::sleep(rem.min(Duration::from_millis(SLEEP_SLICE_MS)));
    }
}

fn spawn_watchdog(
    cfg: &AppConfig,
    running: Arc<AtomicBool>,
    wmi_lock: Arc<Mutex<()>>,
    snapshot: Arc<Mutex<WatchdogSnapshot>>,
    emergency: Arc<AtomicBool>,
    trigger_count: Arc<AtomicU32>,
) -> thread::JoinHandle<()> {
    let interval = Duration::from_secs(cfg.system.watchdog_interval_s.max(2));
    let critical_temp = cfg.system.critical_temp_c;
    let recovery_temp = critical_temp - WATCHDOG_RECOVERY_MARGIN_C;

    thread::spawn(move || {
        // Dedicated COM client on the watchdog thread (never shares IWbemServices across threads).
        let wmi = match WmiClient::connect() {
            Ok(c) if c.hpq_available() => c,
            Ok(_) => {
                tracing::error!("Watchdog: hpqBIntM erişilemedi; yalnızca log modunda çalışacak");
                return;
            }
            Err(e) => {
                tracing::error!("Watchdog: WMI bağlantısı kurulamadı ({e})");
                return;
            }
        };

        let mut stall_ticks: u32 = 0;

        while running.load(Ordering::SeqCst) {
            interruptible_sleep(&running, interval);
            if !running.load(Ordering::SeqCst) {
                break;
            }

            let snap = match snapshot.lock() {
                Ok(s) => s.clone(),
                Err(_) => continue,
            };

            let heartbeat_stale =
                snap.last_heartbeat.elapsed() > Duration::from_secs(WATCHDOG_STALE_HEARTBEAT_S);
            let sensors_lost =
                snap.sensors_ever_ok && snap.cpu_temp_c.is_none() && snap.gpu_temp_c.is_none();
            let hot_cpu = snap.cpu_temp_c.map(|t| t >= critical_temp).unwrap_or(false);
            let hot_gpu = snap.gpu_temp_c.map(|t| t >= critical_temp).unwrap_or(false);

            let max_temp = match (snap.cpu_temp_c, snap.gpu_temp_c) {
                (Some(c), Some(g)) => Some(c.max(g)),
                (Some(c), None) => Some(c),
                (None, Some(g)) => Some(g),
                (None, None) => None,
            };
            let warm_for_stall = max_temp
                .map(|t| t >= WATCHDOG_STALL_MIN_TEMP_C)
                .unwrap_or(false);
            let stall_now = match (snap.commanded_fans, snap.actual_fans) {
                (Some((c1, c2)), Some((a1, a2))) => {
                    warm_for_stall
                        && ((c1 >= WATCHDOG_STALL_MIN_CMD_LEVEL && a1 == 0)
                            || (c2 >= WATCHDOG_STALL_MIN_CMD_LEVEL && a2 == 0))
                }
                _ => false,
            };
            if stall_now {
                stall_ticks = stall_ticks.saturating_add(1);
            } else {
                stall_ticks = 0;
            }
            let fan_stalled = stall_ticks >= 2;

            let reason: Option<&'static str> = if hot_cpu {
                Some("CPU kritik eşiği (>= critical_temp_c) aştı")
            } else if hot_gpu {
                Some("GPU kritik eşiği (>= critical_temp_c) aştı")
            } else if heartbeat_stale {
                Some("Ana döngü heartbeat zaman aşımı (>15s)")
            } else if sensors_lost {
                Some("Tüm sıcaklık sensörleri kayboldu")
            } else if fan_stalled {
                Some("Fan stall tespit edildi (sıcakken 0 RPM)")
            } else {
                None
            };

            let currently_emergency = emergency.load(Ordering::SeqCst);
            if let Some(why) = reason {
                if !currently_emergency {
                    let msg = format!(
                        "Watchdog ACİL DURUM: {why} | cpu={:?} gpu={:?} fans={:?} -> Max Fan (0x27=1)",
                        snap.cpu_temp_c, snap.gpu_temp_c, snap.actual_fans
                    );
                    tracing::error!("{msg}");
                    log_windows_event(EventLevel::Error, EVENT_ID_WATCHDOG_EMERGENCY, &msg);
                    if let Ok(_guard) = wmi_lock.lock() {
                        if let Err(e) = wmi.set_max_fan(true) {
                            tracing::error!("Watchdog: 0x27 Max Fan açılamadı: {e}");
                        }
                    }
                    emergency.store(true, Ordering::SeqCst);
                    trigger_count.fetch_add(1, Ordering::SeqCst);
                }
            } else if currently_emergency {
                let cpu_cool = snap.cpu_temp_c.map(|t| t <= recovery_temp).unwrap_or(false);
                let gpu_cool = snap.gpu_temp_c.map(|t| t <= recovery_temp).unwrap_or(false);
                let both_cool = snap
                    .cpu_temp_c
                    .map(|_| cpu_cool)
                    .unwrap_or(true)
                    && snap.gpu_temp_c.map(|_| gpu_cool).unwrap_or(true);
                if both_cool && !heartbeat_stale && !sensors_lost && !fan_stalled {
                    tracing::info!(
                        "Watchdog normalleşti (<= {recovery_temp:.0}°C); Max Fan kapatılıyor (0x27=0)"
                    );
                    if let Ok(_guard) = wmi_lock.lock() {
                        if let Err(e) = wmi.set_max_fan(false) {
                            tracing::warn!("Watchdog: 0x27 Max Fan kapatılamadı: {e}");
                        }
                    }
                    emergency.store(false, Ordering::SeqCst);
                }
            }
        }
    })
}

/// Verifies `0x2A` concurrent TDP readback after `0x29`.
/// On AC: requires exact match.
/// On DC: HP `8C99` BIOS intentionally clamps 35 W -> 30 W on battery, so `15..=target_w` is valid.
pub fn is_tdp_readback_ok(on_ac: bool, target_w: u8, observed: Option<u8>) -> bool {
    match (on_ac, observed) {
        (true, Some(v)) => v == target_w,
        (false, Some(v)) => v <= target_w && v >= 15,
        (_, None) => false,
    }
}

/// Applies the full verified HP V1 power profile in strict Phase 2 order:
/// `0x1A` (mode) -> `0x22` (GPU power) -> `0x29` (concurrent TDP / Smart Performance Gain).
fn apply_power_profile(
    wmi: &WmiClient,
    wmi_lock: &Mutex<()>,
    on_ac: bool,
    gain_w: u8,
    ppab: bool,
    fan_control_by_bios: bool,
) -> Result<(u8, u8), String> {
    let _guard = wmi_lock
        .lock()
        .map_err(|_| "WMI kilidi zehirlendi".to_string())?;

    let (mode, effective_gain, effective_ppab) = if on_ac {
        (ThermalModeV1::Performance, gain_w, ppab)
    } else {
        (ThermalModeV1::Default, 0, false)
    };

    let (mode_payload, _) = wmi
        .set_thermal_mode_v1(mode, fan_control_by_bios)
        .map_err(|e| format!("0x1A hata: {e}"))?;
    let (gpu_payload, _) = wmi
        .set_gpu_power(true, effective_ppab, 1, 87)
        .map_err(|e| format!("0x22 hata: {e}"))?;
    let (base, target, tdp_payload, _) = wmi
        .set_smart_performance_gain(effective_gain)
        .map_err(|e| format!("0x29 hata: {e}"))?;

    thread::sleep(Duration::from_millis(150));
    let verify = wmi
        .get_power_data_decoded()
        .ok()
        .and_then(|d| d.concurrent_tdp_w);
    if !is_tdp_readback_ok(on_ac, target, verify) {
        tracing::warn!(
            "0x2A geri okuma beklenenden farklı ({}): beklenen={target}W, okunan={verify:?}W",
            if on_ac { "AC" } else { "DC" }
        );
    }

    tracing::info!(
        "Güç profili uygulandı ({}, bios_auto={fan_control_by_bios}): 0x1A=[{}] -> 0x22=[{}] -> 0x29=[{}] ({base}W+{effective_gain}W={target}W, verify={verify:?}W)",
        if on_ac { "AC/Perf" } else { "DC/Default" },
        hex_bytes(&mode_payload, 4),
        hex_bytes(&gpu_payload, 4),
        hex_bytes(&tdp_payload, 4)
    );
    Ok((base, target))
}

fn compute_safe_park_levels(cfg: &AppConfig, last_written: Option<(u8, u8)>) -> (u8, u8) {
    let last_f1 = last_written.map(|(f1, _)| f1).unwrap_or(0);
    let park1 = last_f1
        .max(cfg.fan.safe_exit_park_level)
        .clamp(cfg.fan.min_active_level, cfg.fan.max_level);
    let park2 = apply_coupled_offset(park1, cfg.fan.gpu_coupled_offset).min(cfg.max_fan2_level());
    (park1, park2)
}

pub fn run_daemon(opts: DaemonOptions) -> Result<(), Box<dyn std::error::Error>> {
    run_daemon_with_control(opts, DaemonControl::cli_default())
}

pub fn run_daemon_with_control(
    opts: DaemonOptions,
    mut ctrl: DaemonControl,
) -> Result<(), Box<dyn std::error::Error>> {
    let cfg = AppConfig::load(&opts.config_path)?;
    if !is_process_elevated() {
        return Err("Daemon için Yönetici (Admin) veya LocalSystem yetkisi gerekir".into());
    }

    let running = ctrl.running.clone();
    if ctrl.register_ctrlc {
        let r_ctrl = running.clone();
        ctrlc::set_handler(move || {
            r_ctrl.store(false, Ordering::SeqCst);
        })?;
    }

    // Boot-safe WMI connection retry (important when starting as a Windows Service at boot).
    let retry_deadline = Instant::now() + Duration::from_secs(ctrl.startup_retry_secs);
    let wmi = loop {
        match WmiClient::connect() {
            Ok(c) if c.hpq_available() => break c,
            Ok(c) => {
                let note = c
                    .hpq_status_note()
                    .unwrap_or("hpqBIntM örneği bulunamadı")
                    .to_string();
                if Instant::now() >= retry_deadline || !running.load(Ordering::SeqCst) {
                    return Err(format!("root\\WMI\\hpqBIntM erişilemedi: {note}").into());
                }
                tracing::warn!("WMI hpqBIntM henüz hazır değil ({note}); 2 sn sonra tekrar denenecek...");
            }
            Err(e) => {
                if Instant::now() >= retry_deadline || !running.load(Ordering::SeqCst) {
                    return Err(format!("WMI bağlantısı kurulamadı: {e}").into());
                }
                tracing::warn!("WMI henüz hazır değil ({e}); 2 sn sonra tekrar denenecek...");
            }
        }
        interruptible_sleep(&running, Duration::from_secs(2));
        if !running.load(Ordering::SeqCst) {
            return Ok(());
        }
    };

    let sys = wmi.read_system_info();
    if !sys.product.eq_ignore_ascii_case(&cfg.system.expected_board_id) {
        return Err(format!(
            "Anakart uyuşmazlığı: beklenen='{}', algılanan='{}' — daemon başlatılmadı",
            cfg.system.expected_board_id, sys.product
        )
        .into());
    }

    let sd = wmi.get_system_design_data()?;
    if sd.thermal_policy != 1 {
        return Err(format!(
            "Beklenen Thermal Policy V1 yerine V{} döndü — daemon başlatılmadı",
            sd.thermal_policy
        )
        .into());
    }

    // BIOS update guard (strictly read-only undervolt check; NEVER writes 0x37).
    let guard = bios_guard::check_readonly(
        &opts.state_path,
        &cfg.system.expected_board_id,
        &sys.product,
        &sys.bios_version,
    );
    let observed_uv_mv = wmi
        .get_bios_oc_control(3)
        .ok()
        .filter(|r| r.return_code == 0)
        .and_then(|r| decode_voltage_offset(&r.data))
        .map(|v| v.active_mv as i16);

    if guard.bios_changed {
        let msg = format!(
            "BIOS sürümü değişti ({:?} -> {}). Mevcut undervolt={:?} mV. victus-ctl otomatik undervolt yazmaz; sıfırlandıysa 'victus-ctl undervolt --offset-mv -165 --confirm-bios-write' komutunu kullanın.",
            guard.previous_bios_version, guard.current_bios_version, observed_uv_mv
        );
        tracing::warn!("{msg}");
        log_windows_event(EventLevel::Warning, EVENT_ID_BIOS_CHANGED, &msg);
    } else {
        tracing::info!(
            "BIOS Guard: {} ({}) | Undervolt(salt-okunur)={:?} mV",
            sys.bios_version,
            guard.bios_status,
            observed_uv_mv
        );
    }

    // Notify Windows Service Control Manager (if running as a service) that startup succeeded.
    if let Some(on_ready) = ctrl.on_ready.take() {
        on_ready();
    }

    let suspend_guard = match SuspendResumeGuard::register() {
        Ok(g) => {
            tracing::info!("Uyku/uyanma (PBT_APMRESUMEAUTOMATIC) dinleyicisi aktif");
            Some(g)
        }
        Err(e) => {
            tracing::warn!("{e}; yalnızca saat sıçraması fallback'i kullanılacak");
            None
        }
    };

    let wmi_lock = Arc::new(Mutex::new(()));
    let wd_snapshot = Arc::new(Mutex::new(WatchdogSnapshot::new()));
    let wd_emergency = Arc::new(AtomicBool::new(false));
    let wd_triggers = Arc::new(AtomicU32::new(0));

    let wd_handle = spawn_watchdog(
        &cfg,
        running.clone(),
        wmi_lock.clone(),
        wd_snapshot.clone(),
        wd_emergency.clone(),
        wd_triggers.clone(),
    );

    let mut hub = SensorHub::new();
    let mut fan_state = FanControllerState::new();
    let poll_interval = Duration::from_millis(cfg.system.poll_interval_ms);
    let keepalive_interval = Duration::from_secs(cfg.system.keepalive_interval_s.max(5));
    let status_interval = Duration::from_secs(opts.status_interval_s.max(1));
    let run_started = Instant::now();
    let mut last_wall = SystemTime::now();
    let mut last_instant = Instant::now();
    let mut last_keepalive = Instant::now() - keepalive_interval;
    let mut last_status = Instant::now() - status_interval;

    let battery_floor = cfg.battery_floor_percent();
    let max_fan1 = cfg.fan.max_level;
    let max_fan2 = cfg.max_fan2_level();

    let fan_mode = cfg.fan_mode_normalized();
    let fan_control_by_bios = fan_mode == "auto";
    let mut pawnio_retries_left: u8 = if hub.is_pawnio_active() { 0 } else { 3 };
    let mut last_pawnio_retry = Instant::now();

    let mut prev_on_ac: Option<bool> = None;
    let mut prev_wd_emergency = false;
    let mut max_fan_applied = false;
    let mut battery_drain_active = false;
    let mut ir_ppab_throttled = false;
    let mut last_written_fans: Option<(u8, u8)> = None;
    let mut consecutive_wmi_errors: u32 = 0;
    let mut total_wmi_errors: u32 = 0;
    let mut safe_mode_bios_auto = false;
    let mut state_saved = false;
    let mut keepalive_count: u64 = 0;
    let mut fan_write_count: u64 = 0;
    let mut peak_cpu: Option<f64> = None;
    let mut peak_gpu: Option<f64> = None;
    let mut peak_ir: Option<f64> = None;
    let mut last_on_ac = true;

    tracing::info!(
        "victus-ctl daemon başladı | board={} | bios={} | fan_mode={fan_mode} | dual_fan={:?} (delta<={}) | gain={}W | bat_floor=%{} | watchdog={}°C/{}s | keepalive={}s | duration={}",
        sys.product,
        sys.bios_version,
        cfg.fan.dual_fan_mode,
        cfg.fan.max_fan_delta,
        cfg.power.smart_performance_gain_w,
        battery_floor,
        cfg.system.critical_temp_c,
        cfg.system.watchdog_interval_s,
        cfg.system.keepalive_interval_s,
        if opts.duration_secs == 0 {
            "süresiz".to_string()
        } else {
            format!("{}s", opts.duration_secs)
        }
    );

    while running.load(Ordering::SeqCst) {
        if opts.duration_secs > 0 && run_started.elapsed() >= Duration::from_secs(opts.duration_secs)
        {
            tracing::info!("Planlanan süre ({}s) tamamlandı; güvenli çıkış yapılıyor", opts.duration_secs);
            break;
        }

        // Detect wake from sleep via PowerRegisterSuspendResumeNotification or wall-clock jump.
        let now_wall = SystemTime::now();
        let now_instant = Instant::now();
        let wall_delta = now_wall
            .duration_since(last_wall)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let mono_delta = now_instant.duration_since(last_instant).as_secs() as i64;
        let clock_jumped = wall_delta - mono_delta > WALL_CLOCK_WAKE_JUMP_S;
        last_wall = now_wall;
        last_instant = now_instant;

        let resumed = ctrl.external_resume.swap(false, Ordering::SeqCst)
            || suspend_guard
                .as_ref()
                .map(|g| g.take_resumed())
                .unwrap_or(false)
            || clock_jumped;

        if resumed {
            tracing::info!(
                "Uykudan uyanma algılandı (clock_jump={clock_jumped}); profil ve fan eğrisi yeniden uygulanıyor..."
            );
            interruptible_sleep(&running, Duration::from_millis(1500));
            if !running.load(Ordering::SeqCst) {
                break;
            }
            prev_on_ac = None;
            max_fan_applied = false;
            last_written_fans = None;
            last_keepalive = Instant::now() - keepalive_interval;
            log_windows_event(
                EventLevel::Info,
                EVENT_ID_STARTED_OR_RESUMED,
                "victus-ctl uykudan uyanma sonrası profil yeniden uyguluyor",
            );
        }

        // Short boot-time retry for PawnIO (if driver finished loading after SCM started us).
        if pawnio_retries_left > 0 && last_pawnio_retry.elapsed() >= Duration::from_secs(5) {
            last_pawnio_retry = Instant::now();
            if hub.retry_pawnio_if_needed() {
                pawnio_retries_left = 0;
            } else {
                pawnio_retries_left = pawnio_retries_left.saturating_sub(1);
            }
        }

        // Fast daemon polling: skips WMI 0x23[1..=7] and stuck ACPI WQL query.
        let (snap, actual_fans) = {
            let _guard = wmi_lock.lock().ok();
            let s = hub.sample_daemon_fast(
                Some(&wmi),
                cfg.power.max_battery_drain_pct,
                cfg.sensors.fallback_on_error,
            );
            let fans = wmi.get_fan_levels().ok();
            (s, fans)
        };

        let on_ac = snap.battery.on_ac;
        last_on_ac = on_ac;
        let cpu_temp = snap.cpu_effective_temp_c;
        let gpu_temp = snap.gpu.as_ref().map(|g| g.temp_c);
        let ir_temp = snap
            .wmi_sensors
            .iter()
            .find(|s| s.index == 0)
            .and_then(|s| s.temp_c)
            .map(|t| t as f64);

        if let Some(c) = cpu_temp {
            peak_cpu = Some(peak_cpu.map_or(c, |p| p.max(c)));
        }
        if let Some(g) = gpu_temp {
            peak_gpu = Some(peak_gpu.map_or(g, |p| p.max(g)));
        }
        if let Some(ir) = ir_temp {
            peak_ir = Some(peak_ir.map_or(ir, |p| p.max(ir)));
        }

        // AC <-> DC profile transitions, battery drain hysteresis & IR PPAB protection.
        let ac_changed = prev_on_ac != Some(on_ac);
        let next_bat_drain =
            battery_drain_next_state(battery_drain_active, on_ac, snap.battery.percent, battery_floor);
        let bat_drain_changed = next_bat_drain != battery_drain_active;
        let next_ir_ppab = ir_ppab_next_state(
            ir_ppab_throttled,
            on_ac,
            ir_temp,
            cfg.fan.ir_hysteresis_c,
        );
        let ir_ppab_changed = next_ir_ppab != ir_ppab_throttled;

        let target_gain = if on_ac && !next_bat_drain {
            cfg.power.smart_performance_gain_w
        } else {
            0
        };
        let target_ppab = on_ac && !next_ir_ppab;

        if !safe_mode_bios_auto {
            if ac_changed {
                if prev_on_ac.is_some() {
                    tracing::info!(
                        "Güç kaynağı değişti: {} -> {}",
                        if !on_ac { "AC" } else { "DC" },
                        if on_ac { "AC" } else { "DC" }
                    );
                }
                match apply_power_profile(
                    &wmi,
                    &wmi_lock,
                    on_ac,
                    target_gain,
                    target_ppab,
                    fan_control_by_bios,
                ) {
                    Ok(_) => {
                        consecutive_wmi_errors = 0;
                        prev_on_ac = Some(on_ac);
                        battery_drain_active = next_bat_drain;
                        ir_ppab_throttled = next_ir_ppab;
                        if !state_saved {
                            let st = StateFile {
                                board_id: sys.product.clone(),
                                bios_version: sys.bios_version.clone(),
                                last_probe_utc: current_utc_rfc3339_approx(),
                                last_observed_undervolt_mv: observed_uv_mv,
                            };
                            if let Err(e) = bios_guard::save_state(&opts.state_path, &st) {
                                tracing::warn!("state.json kaydedilemedi: {e}");
                            } else {
                                tracing::info!("state.json güncellendi ({})", opts.state_path.display());
                            }
                            log_windows_event(
                                EventLevel::Info,
                                EVENT_ID_STARTED_OR_RESUMED,
                                &format!(
                                    "victus-ctl aktif ({}, BIOS {}, gain={}W)",
                                    sys.product, sys.bios_version, target_gain
                                ),
                            );
                            state_saved = true;
                        }
                    }
                    Err(e) => {
                        consecutive_wmi_errors = consecutive_wmi_errors.saturating_add(1);
                        total_wmi_errors = total_wmi_errors.saturating_add(1);
                        tracing::error!("Güç profili uygulama hatası ({consecutive_wmi_errors}): {e}");
                    }
                }
            } else if ir_ppab_changed || bat_drain_changed {
                let res = wmi_lock.lock().map_err(|_| "WMI kilidi".to_string()).and_then(|_g| {
                    if ir_ppab_changed {
                        wmi.set_gpu_power(true, target_ppab, 1, 87)
                            .map_err(|e| format!("0x22 hata: {e}"))?;
                    }
                    wmi.set_smart_performance_gain(target_gain)
                        .map_err(|e| format!("0x29 hata: {e}"))?;
                    Ok(())
                });
                match res {
                    Ok(()) => {
                        consecutive_wmi_errors = 0;
                        if ir_ppab_changed {
                            if next_ir_ppab {
                                tracing::warn!(
                                    "IR overheat ({:?}°C >= {IR_PPAB_TRIGGER_C}°C): PPAB geçici kapatılıyor (0x22=[1,0,1,87])",
                                    ir_temp
                                );
                            } else {
                                tracing::info!(
                                    "IR soğudu ({:?}°C <= {:.1}°C): PPAB yeniden açılıyor (0x22=[1,1,1,87])",
                                    ir_temp,
                                    IR_PPAB_TRIGGER_C - cfg.fan.ir_hysteresis_c
                                );
                            }
                            ir_ppab_throttled = next_ir_ppab;
                        }
                        if bat_drain_changed {
                            tracing::info!(
                                "Maximum Battery Drain eşiği değişti (pil={:?}%, taban=%{battery_floor}): gain={target_gain}W",
                                snap.battery.percent
                            );
                            battery_drain_active = next_bat_drain;
                        }
                    }
                    Err(e) => {
                        consecutive_wmi_errors = consecutive_wmi_errors.saturating_add(1);
                        total_wmi_errors = total_wmi_errors.saturating_add(1);
                        tracing::error!("Güç/IR/pil güncelleme hatası ({consecutive_wmi_errors}): {e}");
                    }
                }
            }
        }

        let effective_gain = if on_ac && !battery_drain_active {
            cfg.power.smart_performance_gain_w
        } else {
            0
        };
        let effective_ppab = on_ac && !ir_ppab_throttled;

        let now_wd_emergency = wd_emergency.load(Ordering::SeqCst);
        if prev_wd_emergency && !now_wd_emergency {
            tracing::info!("Watchdog acil durumu bitti; fan eğrisi ve keep-alive hemen yenileniyor");
            last_written_fans = None;
            last_keepalive = Instant::now() - keepalive_interval;
            max_fan_applied = false;
        }
        prev_wd_emergency = now_wd_emergency;

        let eval = fan_state.step(&cfg.fan, cpu_temp, gpu_temp, ir_temp);
        let target_pair = (eval.target_fan1_level, eval.target_fan2_level);
        let mut wrote_fan = false;
        let mut sent_keepalive = false;

        if !safe_mode_bios_auto && !now_wd_emergency {
            match fan_mode {
                "auto" => {
                    // BIOS owns fan curve via 0x1A bios_fan_auto=true; do not send 0x2E/0x10.
                }
                "max" => {
                    if !max_fan_applied {
                        let res = wmi_lock.lock().map_err(|_| "WMI kilidi".to_string()).and_then(|_g| {
                            wmi.set_max_fan(true).map_err(|e| format!("0x27 hata: {e}"))?;
                            Ok(())
                        });
                        match res {
                            Ok(()) => {
                                max_fan_applied = true;
                                consecutive_wmi_errors = 0;
                                wrote_fan = true;
                            }
                            Err(e) => {
                                consecutive_wmi_errors = consecutive_wmi_errors.saturating_add(1);
                                total_wmi_errors = total_wmi_errors.saturating_add(1);
                                tracing::error!("Max Fan (0x27) hatası ({consecutive_wmi_errors}): {e}");
                            }
                        }
                    }
                }
                _ => {
                    let need_fan_write = last_written_fans != Some(target_pair);
                    let need_keepalive = last_keepalive.elapsed() >= keepalive_interval;

                    if need_keepalive {
                        let res = wmi_lock.lock().map_err(|_| "WMI kilidi".to_string()).and_then(|_g| {
                            wmi.send_keepalive().map_err(|e| format!("0x10 hata: {e}"))?;
                            wmi.set_fan_levels(target_pair.0, target_pair.1, max_fan1, max_fan2)
                                .map_err(|e| format!("0x2E hata: {e}"))?;
                            Ok(())
                        });
                        match res {
                            Ok(()) => {
                                last_keepalive = Instant::now();
                                last_written_fans = Some(target_pair);
                                keepalive_count = keepalive_count.saturating_add(1);
                                fan_write_count = fan_write_count.saturating_add(1);
                                consecutive_wmi_errors = 0;
                                sent_keepalive = true;
                                wrote_fan = need_fan_write;
                            }
                            Err(e) => {
                                consecutive_wmi_errors = consecutive_wmi_errors.saturating_add(1);
                                total_wmi_errors = total_wmi_errors.saturating_add(1);
                                tracing::error!("Keep-alive / 0x2E hatası ({consecutive_wmi_errors}): {e}");
                            }
                        }
                    } else if need_fan_write {
                        let res = wmi_lock.lock().map_err(|_| "WMI kilidi".to_string()).and_then(|_g| {
                            wmi.set_fan_levels(target_pair.0, target_pair.1, max_fan1, max_fan2)
                                .map_err(|e| format!("0x2E hata: {e}"))?;
                            Ok(())
                        });
                        match res {
                            Ok(()) => {
                                last_written_fans = Some(target_pair);
                                fan_write_count = fan_write_count.saturating_add(1);
                                consecutive_wmi_errors = 0;
                                wrote_fan = true;
                            }
                            Err(e) => {
                                consecutive_wmi_errors = consecutive_wmi_errors.saturating_add(1);
                                total_wmi_errors = total_wmi_errors.saturating_add(1);
                                tracing::error!("Fan yazma (0x2E) hatası ({consecutive_wmi_errors}): {e}");
                            }
                        }
                    }
                }
            }
        }

        if !safe_mode_bios_auto && consecutive_wmi_errors >= cfg.system.max_consecutive_wmi_errors {
            let msg = format!(
                "Ardışık {consecutive_wmi_errors} WMI yazma hatası! Güvenli modda BIOS Auto'ya devrediliyor."
            );
            tracing::error!("{msg}");
            log_windows_event(EventLevel::Error, EVENT_ID_WMI_SAFE_FALLBACK, &msg);
            let (park1, park2) = compute_safe_park_levels(&cfg, last_written_fans);
            if let Ok(_g) = wmi_lock.lock() {
                let mode = if on_ac {
                    ThermalModeV1::Performance
                } else {
                    ThermalModeV1::Default
                };
                let _ = wmi.restore_bios_auto_with_park(mode, park1, park2, max_fan1, max_fan2);
            }
            safe_mode_bios_auto = true;
        }

        if let Ok(mut s) = wd_snapshot.lock() {
            s.last_heartbeat = Instant::now();
            s.cpu_temp_c = cpu_temp;
            s.gpu_temp_c = gpu_temp;
            s.actual_fans = actual_fans;
            s.commanded_fans = last_written_fans;
            if cpu_temp.is_some() || gpu_temp.is_some() {
                s.sensors_ever_ok = true;
            }
        }

        if last_status.elapsed() >= status_interval || wrote_fan || sent_keepalive || ac_changed {
            last_status = Instant::now();
            let actual_s = actual_fans
                .map(|(a1, a2)| format!("{a1}00/{a2}00"))
                .unwrap_or_else(|| "N/A".into());
            let bat_s = snap
                .battery
                .percent
                .map(|p| format!("{p}%"))
                .unwrap_or_else(|| "-".into());
            let mode_s = if safe_mode_bios_auto {
                "SAFE_AUTO"
            } else if wd_emergency.load(Ordering::SeqCst) {
                "WD_MAX"
            } else if on_ac {
                "AC/Perf"
            } else {
                "DC/Def"
            };
            tracing::info!(
                "[t={:>3}s] {mode_s:<7} | CPU={:>4} EWMA={:>4} GPU={:>4} IR={:>3} | Bat={bat_s:>4} Gain={effective_gain}W PPAB={} | TGT={:>2}/{:>2} ACT={actual_s} ({}) | KA={keepalive_count} ERR={total_wmi_errors}{}",
                run_started.elapsed().as_secs(),
                cpu_temp.map(|t| format!("{t:.0}")).unwrap_or_else(|| "-".into()),
                eval.ewma_cpu_c.map(|t| format!("{t:.1}")).unwrap_or_else(|| "-".into()),
                gpu_temp.map(|t| format!("{t:.0}")).unwrap_or_else(|| "-".into()),
                ir_temp.map(|t| format!("{t:.0}")).unwrap_or_else(|| "-".into()),
                if effective_ppab { "ON" } else { "OFF" },
                target_pair.0,
                target_pair.1,
                eval.driving_source,
                if sent_keepalive { " [0x10]" } else { "" }
            );
        }

        interruptible_sleep(&running, poll_interval);
    }

    // --- Graceful Shutdown ---
    running.store(false, Ordering::SeqCst);
    let _ = wd_handle.join();

    let (park1, park2) = compute_safe_park_levels(&cfg, last_written_fans);
    let exit_mode = if last_on_ac {
        ThermalModeV1::Performance
    } else {
        ThermalModeV1::Default
    };
    if let Ok(_g) = wmi_lock.lock() {
        match wmi.restore_bios_auto_with_park(exit_mode, park1, park2, max_fan1, max_fan2) {
            Ok((payload, _)) => tracing::info!(
                "Temiz çıkış: park={park1}00/{park2}00 RPM, 0x27=0, 0x1A=[{}] (bios_auto=true)",
                hex_bytes(&payload, 4)
            ),
            Err(e) => tracing::error!("Temiz çıkış restore_bios_auto_with_park hatası: {e}"),
        }
    }

    tracing::info!(
        "ÖZET: süre={}s | keepalive(0x10)={keepalive_count} | fan_writes={fan_write_count} | peak_cpu={:?} | peak_gpu={:?} | peak_ir={:?} | wmi_errors={total_wmi_errors} | watchdog_triggers={}",
        run_started.elapsed().as_secs(),
        peak_cpu,
        peak_gpu,
        peak_ir,
        wd_triggers.load(Ordering::SeqCst)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_drain_hysteresis_transitions() {
        assert!(!battery_drain_next_state(false, true, Some(60), 60));
        assert!(battery_drain_next_state(false, true, Some(59), 60));
        assert!(battery_drain_next_state(true, true, Some(62), 60));
        assert!(!battery_drain_next_state(true, true, Some(63), 60));
        // On DC always returns false (DC profile already forces 0 W gain).
        assert!(!battery_drain_next_state(true, false, Some(20), 60));
    }

    #[test]
    fn ir_ppab_hysteresis_transitions() {
        assert!(!ir_ppab_next_state(false, true, Some(54.9), 2.0));
        assert!(ir_ppab_next_state(false, true, Some(55.0), 2.0));
        assert!(ir_ppab_next_state(true, true, Some(54.0), 2.0));
        assert!(ir_ppab_next_state(true, true, Some(53.1), 2.0));
        assert!(!ir_ppab_next_state(true, true, Some(53.0), 2.0));
        assert!(!ir_ppab_next_state(true, false, Some(60.0), 2.0));
    }

    #[test]
    fn tdp_readback_accepts_dc_firmware_clamp() {
        assert!(is_tdp_readback_ok(true, 50, Some(50)));
        assert!(!is_tdp_readback_ok(true, 50, Some(35)));
        assert!(is_tdp_readback_ok(false, 35, Some(35)));
        assert!(is_tdp_readback_ok(false, 35, Some(30)));
        assert!(!is_tdp_readback_ok(false, 35, Some(40)));
        assert!(!is_tdp_readback_ok(false, 35, None));
    }
}
