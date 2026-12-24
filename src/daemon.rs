use crate::bios_guard::{
    self, current_utc_rfc3339_approx, evaluate_bios_compatibility, log_windows_event,
    CompatibilityIdentity, EventLevel, StateFile, WritePermission,
};
use crate::config::{AppConfig, DegradedCpuBehavior};
use crate::fan_curve::{apply_coupled_offset, FanControllerState};
use crate::sensors::SensorHub;
use crate::watchdog::{
    spawn_watchdog_with_transport, WatchdogConfig, WatchdogShared, WatchdogSnapshot,
};
use crate::wmi_bios::{
    decode_voltage_offset, hex_bytes, is_process_elevated, BiosReply, PowerDataDecoded,
    ThermalModeV1, WmiClient, WmiError,
};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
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
const EVENT_ID_CPU_DEGRADED: u32 = 2004;

const BATTERY_RELEASE_MARGIN_PCT: u8 = 3;
const IR_PPAB_TRIGGER_C: f64 = 55.0;
const WALL_CLOCK_WAKE_JUMP_S: i64 = 15;
const SLEEP_SLICE_MS: u64 = 250;

// HP 8C99 firmware settle timings (cross-verified with OGH HPOMENBG logs: ~930-2070 ms after 0x1A).
const POST_MODE_SETTLE_MS: u64 = 500;
const POST_GPU_POWER_SETTLE_MS: u64 = 50;
const TDP_VERIFY_WAIT_MS: u64 = 300;
const TDP_RETRY_BACKOFF_MS: u64 = 500;
const TDP_MAX_APPLY_ATTEMPTS: u32 = 3;
const TDP_DRIFT_CHECK_INTERVAL_S: u64 = 120;
const TDP_MISMATCH_RETRY_INTERVAL_S: u64 = 10;
const TDP_MAX_POST_APPLY_FAST_RETRIES: u32 = 3;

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

/// Minimal mockable power-profile transport (excludes `0x37` undervolt).
trait PowerTransport {
    fn set_thermal_mode_v1(
        &self,
        mode: ThermalModeV1,
        fan_control_by_bios: bool,
    ) -> Result<([u8; 4], BiosReply), WmiError>;
    fn set_gpu_power(
        &self,
        ctgp: bool,
        ppab: bool,
        d_state: u8,
        gps_temp_c: u8,
    ) -> Result<([u8; 4], BiosReply), WmiError>;
    fn set_smart_performance_gain(
        &self,
        gain_w: u8,
    ) -> Result<(u8, u8, [u8; 4], BiosReply), WmiError>;
    fn get_power_data_decoded(&self) -> Result<PowerDataDecoded, WmiError>;
}

impl PowerTransport for WmiClient {
    fn set_thermal_mode_v1(
        &self,
        mode: ThermalModeV1,
        fan_control_by_bios: bool,
    ) -> Result<([u8; 4], BiosReply), WmiError> {
        WmiClient::set_thermal_mode_v1(self, mode, fan_control_by_bios)
    }

    fn set_gpu_power(
        &self,
        ctgp: bool,
        ppab: bool,
        d_state: u8,
        gps_temp_c: u8,
    ) -> Result<([u8; 4], BiosReply), WmiError> {
        WmiClient::set_gpu_power(self, ctgp, ppab, d_state, gps_temp_c)
    }

    fn set_smart_performance_gain(
        &self,
        gain_w: u8,
    ) -> Result<(u8, u8, [u8; 4], BiosReply), WmiError> {
        WmiClient::set_smart_performance_gain(self, gain_w)
    }

    fn get_power_data_decoded(&self) -> Result<PowerDataDecoded, WmiError> {
        WmiClient::get_power_data_decoded(self)
    }
}

#[derive(Debug, Clone, Copy)]
struct PowerApplyTiming {
    post_mode_settle: Duration,
    post_gpu_settle: Duration,
    verify_wait: Duration,
    retry_backoff: Duration,
}

impl PowerApplyTiming {
    fn production() -> Self {
        Self {
            post_mode_settle: Duration::from_millis(POST_MODE_SETTLE_MS),
            post_gpu_settle: Duration::from_millis(POST_GPU_POWER_SETTLE_MS),
            verify_wait: Duration::from_millis(TDP_VERIFY_WAIT_MS),
            retry_backoff: Duration::from_millis(TDP_RETRY_BACKOFF_MS),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PowerProfileRequest {
    on_ac: bool,
    gain_w: u8,
    ppab: bool,
    fan_control_by_bios: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PowerApplyOutcome {
    base_w: u8,
    target_w: u8,
    verified_w: Option<u8>,
    matched: bool,
    attempts: u32,
}

/// Applies the full verified HP V1 power profile in strict order with firmware settle delays:
/// `0x1A` -> settle (500 ms) -> `0x22` -> settle (50 ms) -> `0x29` -> verify `0x2A` (up to 3x).
/// Never holds `wmi_lock` across sleep intervals so the watchdog stays responsive.
fn apply_power_profile_with_transport<T: PowerTransport>(
    wmi: &T,
    wmi_lock: &Mutex<()>,
    running: &AtomicBool,
    req: PowerProfileRequest,
    timing: PowerApplyTiming,
) -> Result<PowerApplyOutcome, String> {
    let PowerProfileRequest {
        on_ac,
        gain_w,
        ppab,
        fan_control_by_bios,
    } = req;
    let (mode, effective_gain, effective_ppab) = if on_ac {
        (ThermalModeV1::Performance, gain_w, ppab)
    } else {
        (ThermalModeV1::Default, 0, false)
    };

    let mode_payload = {
        let _guard = wmi_lock
            .lock()
            .map_err(|_| "WMI kilidi zehirlendi".to_string())?;
        let (p, _) = wmi
            .set_thermal_mode_v1(mode, fan_control_by_bios)
            .map_err(|e| format!("0x1A hata: {e}"))?;
        p
    };
    interruptible_sleep(running, timing.post_mode_settle);
    if !running.load(Ordering::SeqCst) {
        return Err("Kapanış sinyali alındı".into());
    }

    let gpu_payload = {
        let _guard = wmi_lock
            .lock()
            .map_err(|_| "WMI kilidi zehirlendi".to_string())?;
        let (p, _) = wmi
            .set_gpu_power(true, effective_ppab, 1, 87)
            .map_err(|e| format!("0x22 hata: {e}"))?;
        p
    };
    interruptible_sleep(running, timing.post_gpu_settle);

    let mut last_base = 0u8;
    let mut last_target = 0u8;
    let mut last_tdp_payload = [0u8; 4];
    let mut last_verify: Option<u8> = None;
    let mut matched = false;
    let mut attempts = 0u32;

    for attempt in 1..=TDP_MAX_APPLY_ATTEMPTS {
        if !running.load(Ordering::SeqCst) {
            break;
        }
        attempts = attempt;

        if attempt == TDP_MAX_APPLY_ATTEMPTS {
            // Final retry: re-assert 0x22 as well in case the EC reset GPU power state after 0x1A.
            {
                let _guard = wmi_lock
                    .lock()
                    .map_err(|_| "WMI kilidi zehirlendi".to_string())?;
                wmi.set_gpu_power(true, effective_ppab, 1, 87)
                    .map_err(|e| format!("0x22 tekrar hata: {e}"))?;
            }
            interruptible_sleep(running, timing.post_gpu_settle);
        }

        let (base, target, tdp_payload) = {
            let _guard = wmi_lock
                .lock()
                .map_err(|_| "WMI kilidi zehirlendi".to_string())?;
            let (b, t, p, _) = wmi
                .set_smart_performance_gain(effective_gain)
                .map_err(|e| format!("0x29 hata: {e}"))?;
            (b, t, p)
        };
        last_base = base;
        last_target = target;
        last_tdp_payload = tdp_payload;

        interruptible_sleep(running, timing.verify_wait);

        let verify = {
            let _guard = wmi_lock
                .lock()
                .map_err(|_| "WMI kilidi zehirlendi".to_string())?;
            wmi.get_power_data_decoded()
                .ok()
                .and_then(|d| d.concurrent_tdp_w)
        };
        last_verify = verify;

        if is_tdp_readback_ok(on_ac, target, verify) {
            matched = true;
            break;
        }

        if attempt < TDP_MAX_APPLY_ATTEMPTS {
            tracing::info!(
                "0x2A geri okuma henüz oturmadı ({}): beklenen={target}W, okunan={verify:?}W; 0x29 yeniden deneniyor ({attempt}/{TDP_MAX_APPLY_ATTEMPTS})",
                if on_ac { "AC" } else { "DC" }
            );
            interruptible_sleep(running, timing.retry_backoff);
        }
    }

    if !matched {
        tracing::warn!(
            "0x2A geri okuma beklenenden farklı ({}, {attempts} deneme sonrası): beklenen={last_target}W, okunan={last_verify:?}W",
            if on_ac { "AC" } else { "DC" }
        );
    }

    tracing::info!(
        "Güç profili uygulandı ({}, bios_auto={fan_control_by_bios}): 0x1A=[{}] -> 0x22=[{}] -> 0x29=[{}] ({last_base}W+{effective_gain}W={last_target}W, verify={last_verify:?}W, attempts={attempts})",
        if on_ac { "AC/Perf" } else { "DC/Default" },
        hex_bytes(&mode_payload, 4),
        hex_bytes(&gpu_payload, 4),
        hex_bytes(&last_tdp_payload, 4)
    );

    Ok(PowerApplyOutcome {
        base_w: last_base,
        target_w: last_target,
        verified_w: last_verify,
        matched,
        attempts,
    })
}

/// Checks live `0x2A` concurrent TDP and re-applies `0x29` if firmware drifted (e.g. back to 35 W).
/// Returns `(observed_after, matched, healed)`.
fn check_and_heal_tdp_drift<T: PowerTransport>(
    wmi: &T,
    wmi_lock: &Mutex<()>,
    running: &AtomicBool,
    on_ac: bool,
    effective_gain_w: u8,
    expected_tdp_w: u8,
    verify_wait: Duration,
) -> Result<(Option<u8>, bool, bool), String> {
    let observed = {
        let _guard = wmi_lock
            .lock()
            .map_err(|_| "WMI kilidi zehirlendi".to_string())?;
        wmi.get_power_data_decoded()
            .ok()
            .and_then(|d| d.concurrent_tdp_w)
    };

    if is_tdp_readback_ok(on_ac, expected_tdp_w, observed) {
        return Ok((observed, true, false));
    }

    tracing::warn!(
        "0x2A concurrent TDP sapması algılandı (beklenen={expected_tdp_w}W, okunan={observed:?}W); 0x29 ({effective_gain_w}W gain) yeniden uygulanıyor"
    );

    let target = {
        let _guard = wmi_lock
            .lock()
            .map_err(|_| "WMI kilidi zehirlendi".to_string())?;
        let (_, t, _, _) = wmi
            .set_smart_performance_gain(effective_gain_w)
            .map_err(|e| format!("0x29 drift düzeltme hata: {e}"))?;
        t
    };
    interruptible_sleep(running, verify_wait);

    let after = {
        let _guard = wmi_lock
            .lock()
            .map_err(|_| "WMI kilidi zehirlendi".to_string())?;
        wmi.get_power_data_decoded()
            .ok()
            .and_then(|d| d.concurrent_tdp_w)
    };
    let matched = is_tdp_readback_ok(on_ac, target, after);
    if matched {
        tracing::info!(
            "0x2A concurrent TDP düzeltildi: {observed:?}W -> {after:?}W (hedef={target}W)"
        );
    } else {
        tracing::warn!("0x2A concurrent TDP hâlâ farklı: beklenen={target}W, okunan={after:?}W");
    }
    Ok((after, matched, matched))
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
                tracing::warn!(
                    "WMI hpqBIntM henüz hazır değil ({note}); 2 sn sonra tekrar denenecek..."
                );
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
    let sd = wmi.get_system_design_data()?;

    // Enforce unified (board_id, thermal_policy, bios_version) compatibility policy BEFORE any write.
    let identity = CompatibilityIdentity {
        board_id: sys.product.clone(),
        thermal_policy: sd.thermal_policy,
        bios_version: sys.bios_version.clone(),
    };
    match evaluate_bios_compatibility(
        &cfg.system.expected_board_id,
        &cfg.system.verified_bios_versions,
        cfg.system.bios_policy,
        &identity,
    ) {
        WritePermission::Allowed => {}
        WritePermission::AllowedWithWarning(msg) => {
            tracing::warn!("{msg}");
            log_windows_event(EventLevel::Warning, EVENT_ID_BIOS_CHANGED, &msg);
        }
        WritePermission::BlockedReadOnly(msg) => {
            tracing::error!("{msg}");
            log_windows_event(EventLevel::Error, EVENT_ID_BIOS_CHANGED, &msg);
            return Err(msg.into());
        }
    }

    let fan_mode = cfg.fan_mode_normalized();
    if fan_mode == "curve" && !sd.sw_fan_control {
        return Err(
            "0x28 sw_fan_control=false — bu BIOS/anakartta yazılım fan eğrisi desteklenmiyor"
                .into(),
        );
    }

    // BIOS update guard (strictly read-only undervolt check; NEVER writes 0x37).
    let guard = bios_guard::check_readonly(
        &opts.state_path,
        &cfg.system.expected_board_id,
        &cfg.system.verified_bios_versions,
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
            "BIOS Guard: {} ({}, policy={:?}, allowlist={}) | Undervolt(salt-okunur)={:?} mV",
            sys.bios_version,
            guard.bios_status,
            cfg.system.bios_policy,
            guard.bios_in_verified_list,
            observed_uv_mv
        );
    }

    let max_fan1 = cfg.fan.max_level;
    let max_fan2 = cfg.max_fan2_level();
    let (init_park1, init_park2) = compute_safe_park_levels(&cfg, None);

    let wmi_lock = Arc::new(Mutex::new(()));
    let wd_snapshot = Arc::new(Mutex::new(WatchdogSnapshot::new()));
    let wd_shared = WatchdogShared::new(running.clone(), wmi_lock.clone(), wd_snapshot.clone());
    let wd_cfg = WatchdogConfig::for_daemon(
        cfg.system.watchdog_interval_s,
        cfg.system.critical_temp_c,
        cfg.system.no_sensor_startup_grace_s,
        init_park1,
        init_park2,
        max_fan1,
        max_fan2,
    );
    let wd_max_silence = Duration::from_secs(cfg.system.watchdog_interval_s.max(2) * 3 + 10);

    // Start and verify independent watchdog BEFORE signaling SERVICE_RUNNING to SCM.
    let wd_handle = spawn_watchdog_with_transport(wd_cfg, wd_shared.clone(), WmiClient::connect)
        .map_err(|e| {
            format!(
                "Bağımsız Thermal Watchdog başlatılamadı (güvenlik gereği daemon durduruldu): {e}"
            )
        })?;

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
    let fan_control_by_bios = fan_mode == "auto";
    let mut pawnio_boot_retries_left: u8 = if hub.is_pawnio_active() { 0 } else { 3 };
    let mut last_pawnio_retry = Instant::now();

    let mut prev_on_ac: Option<bool> = None;
    let mut prev_wd_emergency = false;
    let mut max_fan_applied = false;
    let mut battery_drain_active = false;
    let mut ir_ppab_throttled = false;
    let mut cpu_degraded_active = false;
    let mut bios_auto_for_degraded = false;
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
    let power_timing = PowerApplyTiming::production();
    let mut base_tdp_w: u8 = sd.default_concurrent_tdp;
    let mut last_verified_tdp_w: Option<u8> = None;
    let mut tdp_verified_ok = false;
    let mut tdp_mismatch_retries: u32 = 0;
    let mut last_tdp_check = Instant::now();

    tracing::info!(
        "victus-ctl daemon başladı | board={} | bios={} (policy={:?}) | fan_mode={fan_mode} | dual_fan={:?} (delta<={}) | gain={}W | bat_floor=%{} | watchdog={}°C/{}s (startup_grace={}s) | keepalive={}s | degraded_cpu={:?}/floor={} | duration={}",
        sys.product,
        sys.bios_version,
        cfg.system.bios_policy,
        cfg.fan.dual_fan_mode,
        cfg.fan.max_fan_delta,
        cfg.power.smart_performance_gain_w,
        battery_floor,
        cfg.system.critical_temp_c,
        cfg.system.watchdog_interval_s,
        cfg.system.no_sensor_startup_grace_s,
        cfg.system.keepalive_interval_s,
        cfg.sensors.degraded_cpu_behavior,
        cfg.sensors.degraded_cpu_floor_level,
        if opts.duration_secs == 0 {
            "süresiz".to_string()
        } else {
            format!("{}s", opts.duration_secs)
        }
    );

    while running.load(Ordering::SeqCst) {
        if opts.duration_secs > 0
            && run_started.elapsed() >= Duration::from_secs(opts.duration_secs)
        {
            tracing::info!(
                "Planlanan süre ({}s) tamamlandı; güvenli çıkış yapılıyor",
                opts.duration_secs
            );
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

        // Boot-time fast retry (5s x 3), then periodic recovery retry (30s) while degraded.
        let retry_interval = if pawnio_boot_retries_left > 0 {
            Duration::from_secs(5)
        } else {
            Duration::from_secs(30)
        };
        if !hub.is_pawnio_active() && last_pawnio_retry.elapsed() >= retry_interval {
            last_pawnio_retry = Instant::now();
            if hub.retry_pawnio_if_needed() {
                pawnio_boot_retries_left = 0;
            } else {
                pawnio_boot_retries_left = pawnio_boot_retries_left.saturating_sub(1);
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
        // Strictly separated sensors (PCH/IR/GPU NEVER masquerade as CPU package die temp).
        let cpu_temp = snap.temps.cpu_package_c;
        let gpu_temp = snap.temps.gpu_c;
        let ir_temp = snap.temps.chassis_ir_c;

        // Track explicit CPU Degraded Mode transitions.
        if snap.cpu_sensor_degraded && !cpu_degraded_active {
            cpu_degraded_active = true;
            let msg = format!(
                "CPU Degraded Mode başladı: PawnIO IntelMSR erişilemiyor. Davranış={:?}, floor={}, GPU/IR sensörleri ayrı tutuluyor; CPU termal watchdog koruması devre dışı.",
                cfg.sensors.degraded_cpu_behavior, cfg.sensors.degraded_cpu_floor_level
            );
            tracing::warn!("{msg}");
            log_windows_event(EventLevel::Warning, EVENT_ID_CPU_DEGRADED, &msg);
        } else if !snap.cpu_sensor_degraded && cpu_degraded_active {
            cpu_degraded_active = false;
            if bios_auto_for_degraded {
                bios_auto_for_degraded = false;
                prev_on_ac = None; // Re-apply 0x1A->0x22->0x29 with curve ownership restored
                last_written_fans = None;
                last_keepalive = Instant::now() - keepalive_interval;
            }
            tracing::info!("CPU Degraded Mode sona erdi: PawnIO IntelMSR tekrar aktif");
        }

        let want_bios_auto_for_degraded = cpu_degraded_active
            && (cfg.sensors.degraded_cpu_behavior == DegradedCpuBehavior::BiosAuto
                || !cfg.sensors.fallback_on_error);
        if want_bios_auto_for_degraded && !bios_auto_for_degraded && !safe_mode_bios_auto {
            let (park1, park2) = compute_safe_park_levels(&cfg, last_written_fans);
            if let Ok(_g) = wmi_lock.lock() {
                let mode = if on_ac {
                    ThermalModeV1::Performance
                } else {
                    ThermalModeV1::Default
                };
                if wmi
                    .restore_bios_auto_with_park(mode, park1, park2, max_fan1, max_fan2)
                    .is_ok()
                {
                    bios_auto_for_degraded = true;
                    last_written_fans = None;
                    tracing::warn!(
                        "CPU Degraded Mode (bios_auto): fan kontrolü güvenli park ({park1}00/{park2}00 RPM) ile BIOS Auto'ya devredildi"
                    );
                }
            }
        }

        let effective_bios_fan_auto = fan_control_by_bios || bios_auto_for_degraded;
        let degraded_cpu_floor = if cpu_degraded_active && !want_bios_auto_for_degraded {
            Some(cfg.sensors.degraded_cpu_floor_level)
        } else {
            None
        };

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
        let next_bat_drain = battery_drain_next_state(
            battery_drain_active,
            on_ac,
            snap.battery.percent,
            battery_floor,
        );
        let bat_drain_changed = next_bat_drain != battery_drain_active;
        let next_ir_ppab =
            ir_ppab_next_state(ir_ppab_throttled, on_ac, ir_temp, cfg.fan.ir_hysteresis_c);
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
                match apply_power_profile_with_transport(
                    &wmi,
                    &wmi_lock,
                    &running,
                    PowerProfileRequest {
                        on_ac,
                        gain_w: target_gain,
                        ppab: target_ppab,
                        fan_control_by_bios: effective_bios_fan_auto,
                    },
                    power_timing,
                ) {
                    Ok(outcome) => {
                        consecutive_wmi_errors = 0;
                        prev_on_ac = Some(on_ac);
                        battery_drain_active = next_bat_drain;
                        ir_ppab_throttled = next_ir_ppab;
                        if outcome.base_w > 0 {
                            base_tdp_w = outcome.base_w;
                        }
                        last_verified_tdp_w = outcome.verified_w;
                        tdp_verified_ok = outcome.matched;
                        tdp_mismatch_retries = 0;
                        last_tdp_check = Instant::now();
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
                                tracing::info!(
                                    "state.json güncellendi ({})",
                                    opts.state_path.display()
                                );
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
                        tracing::error!(
                            "Güç profili uygulama hatası ({consecutive_wmi_errors}): {e}"
                        );
                    }
                }
            } else if ir_ppab_changed || bat_drain_changed {
                let res: Result<(u8, u8, Option<u8>), String> = (|| {
                    if ir_ppab_changed {
                        let _g = wmi_lock.lock().map_err(|_| "WMI kilidi".to_string())?;
                        wmi.set_gpu_power(true, target_ppab, 1, 87)
                            .map_err(|e| format!("0x22 hata: {e}"))?;
                        drop(_g);
                        interruptible_sleep(&running, power_timing.post_gpu_settle);
                    }
                    let (b, t) = {
                        let _g = wmi_lock.lock().map_err(|_| "WMI kilidi".to_string())?;
                        let (b, t, _, _) = wmi
                            .set_smart_performance_gain(target_gain)
                            .map_err(|e| format!("0x29 hata: {e}"))?;
                        (b, t)
                    };
                    interruptible_sleep(&running, power_timing.verify_wait);
                    let verify = {
                        let _g = wmi_lock.lock().map_err(|_| "WMI kilidi".to_string())?;
                        wmi.get_power_data_decoded()
                            .ok()
                            .and_then(|d| d.concurrent_tdp_w)
                    };
                    Ok((b, t, verify))
                })();
                match res {
                    Ok((b, t, verify)) => {
                        consecutive_wmi_errors = 0;
                        if b > 0 {
                            base_tdp_w = b;
                        }
                        last_verified_tdp_w = verify;
                        tdp_verified_ok = is_tdp_readback_ok(on_ac, t, verify);
                        tdp_mismatch_retries = 0;
                        last_tdp_check = Instant::now();
                        if !tdp_verified_ok {
                            tracing::warn!(
                                "0x2A güncelleme sonrası farklı ({}): beklenen={t}W, okunan={verify:?}W",
                                if on_ac { "AC" } else { "DC" }
                            );
                        }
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
                        tracing::error!(
                            "Güç/IR/pil güncelleme hatası ({consecutive_wmi_errors}): {e}"
                        );
                    }
                }
            } else if on_ac && prev_on_ac == Some(true) {
                let check_interval =
                    if !tdp_verified_ok && tdp_mismatch_retries < TDP_MAX_POST_APPLY_FAST_RETRIES {
                        Duration::from_secs(TDP_MISMATCH_RETRY_INTERVAL_S)
                    } else {
                        Duration::from_secs(TDP_DRIFT_CHECK_INTERVAL_S)
                    };
                if last_tdp_check.elapsed() >= check_interval {
                    last_tdp_check = Instant::now();
                    let expected_tdp = base_tdp_w.saturating_add(target_gain);
                    match check_and_heal_tdp_drift(
                        &wmi,
                        &wmi_lock,
                        &running,
                        on_ac,
                        target_gain,
                        expected_tdp,
                        power_timing.verify_wait,
                    ) {
                        Ok((observed, matched, _healed)) => {
                            last_verified_tdp_w = observed;
                            tdp_verified_ok = matched;
                            if matched {
                                tdp_mismatch_retries = 0;
                            } else {
                                tdp_mismatch_retries = tdp_mismatch_retries.saturating_add(1);
                            }
                        }
                        Err(e) => {
                            tracing::warn!("0x2A drift kontrol hatası: {e}");
                        }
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

        let now_wd_emergency = wd_shared.emergency.load(Ordering::SeqCst);
        if prev_wd_emergency && !now_wd_emergency {
            tracing::info!(
                "Watchdog acil durumu bitti; fan eğrisi ve keep-alive hemen yenileniyor"
            );
            last_written_fans = None;
            last_keepalive = Instant::now() - keepalive_interval;
            max_fan_applied = false;
        }
        prev_wd_emergency = now_wd_emergency;

        let eval = fan_state.step(&cfg.fan, cpu_temp, gpu_temp, ir_temp, degraded_cpu_floor);
        let target_pair = (eval.target_fan1_level, eval.target_fan2_level);
        let mut wrote_fan = false;
        let mut sent_keepalive = false;

        if !safe_mode_bios_auto && !now_wd_emergency && !bios_auto_for_degraded {
            match fan_mode {
                "auto" => {
                    // BIOS owns fan curve via 0x1A bios_fan_auto=true; do not send 0x2E/0x10.
                }
                "max" => {
                    if !max_fan_applied {
                        let res = wmi_lock
                            .lock()
                            .map_err(|_| "WMI kilidi".to_string())
                            .and_then(|_g| {
                                wmi.set_max_fan(true)
                                    .map_err(|e| format!("0x27 hata: {e}"))?;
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
                                tracing::error!(
                                    "Max Fan (0x27) hatası ({consecutive_wmi_errors}): {e}"
                                );
                            }
                        }
                    }
                }
                _ => {
                    let need_fan_write = last_written_fans != Some(target_pair);
                    let need_keepalive = last_keepalive.elapsed() >= keepalive_interval;

                    if need_keepalive {
                        let res = wmi_lock
                            .lock()
                            .map_err(|_| "WMI kilidi".to_string())
                            .and_then(|_g| {
                                wmi.send_keepalive()
                                    .map_err(|e| format!("0x10 hata: {e}"))?;
                                wmi.set_fan_levels(
                                    target_pair.0,
                                    target_pair.1,
                                    max_fan1,
                                    max_fan2,
                                )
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
                                tracing::error!(
                                    "Keep-alive / 0x2E hatası ({consecutive_wmi_errors}): {e}"
                                );
                            }
                        }
                    } else if need_fan_write {
                        let res = wmi_lock
                            .lock()
                            .map_err(|_| "WMI kilidi".to_string())
                            .and_then(|_g| {
                                wmi.set_fan_levels(
                                    target_pair.0,
                                    target_pair.1,
                                    max_fan1,
                                    max_fan2,
                                )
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
                                tracing::error!(
                                    "Fan yazma (0x2E) hatası ({consecutive_wmi_errors}): {e}"
                                );
                            }
                        }
                    }
                }
            }
        } else if !safe_mode_bios_auto
            && now_wd_emergency
            && !bios_auto_for_degraded
            && fan_mode != "auto"
            && last_keepalive.elapsed() >= keepalive_interval
        {
            // Keep sending 0x10 keep-alive during WD_MAX so HP 8C99 EC failsafe timer
            // (~120s) never expires while watchdog holds 0x27=1. Do NOT send 0x2E here.
            match wmi_lock
                .lock()
                .map_err(|_| "WMI kilidi".to_string())
                .and_then(|_g| {
                    wmi.send_keepalive()
                        .map_err(|e| format!("0x10 hata: {e}"))?;
                    Ok(())
                }) {
                Ok(()) => {
                    last_keepalive = Instant::now();
                    keepalive_count = keepalive_count.saturating_add(1);
                    sent_keepalive = true;
                    consecutive_wmi_errors = 0;
                }
                Err(e) => {
                    tracing::warn!("WD_MAX sırasında 0x10 keep-alive hatası: {e}");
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

        // Bidirectional supervision: if the watchdog thread died or stopped beating,
        // drop immediately to SAFE_AUTO (never run unprotected!).
        if !safe_mode_bios_auto && !wd_handle.is_healthy(wd_max_silence) {
            let msg = format!(
                "Watchdog sağlık kontrolü başarısız (sessizlik > {}s veya thread sonlandı)! Güvenli BIOS Auto moduna devrediliyor.",
                wd_max_silence.as_secs()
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
            s.cpu_package_c = cpu_temp;
            s.gpu_c = gpu_temp;
            s.ir_c = ir_temp;
            s.actual_fans = actual_fans;
            s.commanded_fans = last_written_fans;
            s.desired_fans = Some(target_pair);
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
            } else if wd_shared.emergency.load(Ordering::SeqCst) {
                "WD_MAX"
            } else if cpu_degraded_active {
                "DEG_CPU"
            } else if on_ac {
                "AC/Perf"
            } else {
                "DC/Def"
            };
            let gain_s = match (last_verified_tdp_w, tdp_verified_ok) {
                (Some(v), true) => format!("{effective_gain}W({v}W)"),
                (Some(v), false) => format!("{effective_gain}W({v}W!)"),
                (None, _) => format!("{effective_gain}W(?)"),
            };
            tracing::info!(
                "[t={:>3}s] {mode_s:<7} | CPU={:>4} EWMA={:>4} GPU={:>4} IR={:>3} | Bat={bat_s:>4} Gain={gain_s} PPAB={} | TGT={:>2}/{:>2} ACT={actual_s} ({}) | KA={keepalive_count} ERR={total_wmi_errors}{}",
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
        wd_shared.trigger_count.load(Ordering::SeqCst)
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

    struct MockPowerBios {
        readbacks: Mutex<std::collections::VecDeque<Option<u8>>>,
        last_readback: Mutex<Option<u8>>,
        tdp_writes: Mutex<Vec<u8>>,
        gpu_writes: Mutex<u32>,
    }

    impl MockPowerBios {
        fn new(readbacks: Vec<Option<u8>>) -> Self {
            Self {
                readbacks: Mutex::new(readbacks.into()),
                last_readback: Mutex::new(Some(35)),
                tdp_writes: Mutex::new(Vec::new()),
                gpu_writes: Mutex::new(0),
            }
        }

        fn ok_reply() -> BiosReply {
            BiosReply {
                return_code: 0,
                return_code_label: "OK".into(),
                data: vec![],
            }
        }
    }

    impl PowerTransport for MockPowerBios {
        fn set_thermal_mode_v1(
            &self,
            mode: ThermalModeV1,
            fan_control_by_bios: bool,
        ) -> Result<([u8; 4], BiosReply), WmiError> {
            Ok((
                [0xFF, mode.as_v1_byte(), u8::from(fan_control_by_bios), 0],
                Self::ok_reply(),
            ))
        }

        fn set_gpu_power(
            &self,
            ctgp: bool,
            ppab: bool,
            d_state: u8,
            gps_temp_c: u8,
        ) -> Result<([u8; 4], BiosReply), WmiError> {
            *self.gpu_writes.lock().unwrap() += 1;
            Ok((
                [u8::from(ctgp), u8::from(ppab), d_state, gps_temp_c],
                Self::ok_reply(),
            ))
        }

        fn set_smart_performance_gain(
            &self,
            gain_w: u8,
        ) -> Result<(u8, u8, [u8; 4], BiosReply), WmiError> {
            let target = 35u8.saturating_add(gain_w);
            self.tdp_writes.lock().unwrap().push(target);
            Ok((35, target, [0xFF, 0xFF, 0xFF, target], Self::ok_reply()))
        }

        fn get_power_data_decoded(&self) -> Result<PowerDataDecoded, WmiError> {
            let mut q = self.readbacks.lock().unwrap();
            let val = if let Some(v) = q.pop_front() {
                *self.last_readback.lock().unwrap() = v;
                v
            } else {
                *self.last_readback.lock().unwrap()
            };
            Ok(PowerDataDecoded {
                return_code: 0,
                return_code_label: "OK".into(),
                pl4_w: Some(200),
                concurrent_tdp_w: val,
                raw_prefix: vec![0; 16],
            })
        }
    }

    fn fast_power_timing() -> PowerApplyTiming {
        PowerApplyTiming {
            post_mode_settle: Duration::from_millis(1),
            post_gpu_settle: Duration::from_millis(1),
            verify_wait: Duration::from_millis(1),
            retry_backoff: Duration::from_millis(1),
        }
    }

    #[test]
    fn apply_power_profile_retries_0x29_after_stale_35w_readback() {
        let mock = MockPowerBios::new(vec![Some(35), Some(50)]);
        let lock = Mutex::new(());
        let running = AtomicBool::new(true);

        let out = apply_power_profile_with_transport(
            &mock,
            &lock,
            &running,
            PowerProfileRequest {
                on_ac: true,
                gain_w: 15,
                ppab: true,
                fan_control_by_bios: false,
            },
            fast_power_timing(),
        )
        .unwrap();

        assert!(out.matched);
        assert_eq!(out.attempts, 2);
        assert_eq!(out.verified_w, Some(50));
        assert_eq!(*mock.tdp_writes.lock().unwrap(), vec![50, 50]);
    }

    #[test]
    fn apply_power_profile_reports_mismatch_after_max_retries() {
        let mock = MockPowerBios::new(vec![Some(35), Some(35), Some(35)]);
        let lock = Mutex::new(());
        let running = AtomicBool::new(true);

        let out = apply_power_profile_with_transport(
            &mock,
            &lock,
            &running,
            PowerProfileRequest {
                on_ac: true,
                gain_w: 15,
                ppab: true,
                fan_control_by_bios: false,
            },
            fast_power_timing(),
        )
        .unwrap();

        assert!(!out.matched);
        assert_eq!(out.attempts, TDP_MAX_APPLY_ATTEMPTS);
        assert_eq!(out.verified_w, Some(35));
        assert_eq!(*mock.gpu_writes.lock().unwrap(), 2); // initial + final retry re-assert
    }

    #[test]
    fn apply_power_profile_accepts_dc_30w_clamp_on_first_attempt() {
        let mock = MockPowerBios::new(vec![Some(30)]);
        let lock = Mutex::new(());
        let running = AtomicBool::new(true);

        let out = apply_power_profile_with_transport(
            &mock,
            &lock,
            &running,
            PowerProfileRequest {
                on_ac: false,
                gain_w: 15,
                ppab: true,
                fan_control_by_bios: false,
            },
            fast_power_timing(),
        )
        .unwrap();

        assert!(out.matched);
        assert_eq!(out.attempts, 1);
        assert_eq!(out.target_w, 35);
        assert_eq!(out.verified_w, Some(30));
    }

    #[test]
    fn tdp_drift_check_heals_35w_back_to_50w() {
        let mock = MockPowerBios::new(vec![Some(35), Some(50)]);
        let lock = Mutex::new(());
        let running = AtomicBool::new(true);

        let (after, matched, healed) = check_and_heal_tdp_drift(
            &mock,
            &lock,
            &running,
            true,
            15,
            50,
            Duration::from_millis(1),
        )
        .unwrap();

        assert_eq!(after, Some(50));
        assert!(matched);
        assert!(healed);
        assert_eq!(*mock.tdp_writes.lock().unwrap(), vec![50]);
    }
}
