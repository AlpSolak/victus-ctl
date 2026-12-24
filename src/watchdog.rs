use crate::bios_guard::{log_windows_event, EventLevel};
use crate::wmi_bios::{BiosTransport, ThermalModeV1, WmiError};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

pub const EVENT_ID_WATCHDOG_EMERGENCY: u32 = 3001;

const WATCHDOG_RECOVERY_MARGIN_C: f64 = 8.0;
const WATCHDOG_STALE_HEARTBEAT_S: u64 = 15;
const WATCHDOG_STALL_MIN_TEMP_C: f64 = 70.0;
const WATCHDOG_STALL_MIN_CMD_LEVEL: u8 = 25;
const WATCHDOG_CEILING_TOLERANCE: u8 = 2;
const SLEEP_SLICE_MS: u64 = 50;
const LOCK_POLL_MS: u64 = 20;

#[derive(Debug, Clone)]
pub struct WatchdogConfig {
    pub interval: Duration,
    pub critical_temp_c: f64,
    pub recovery_margin_c: f64,
    pub stale_heartbeat: Duration,
    pub startup_no_sensor_grace: Duration,
    pub emergency_lock_timeout: Duration,
    pub startup_handshake_timeout: Duration,
    pub initial_connect_attempts: u32,
    pub reconnect_backoff: Duration,
    pub park_fan1: u8,
    pub park_fan2: u8,
    pub max_fan1: u8,
    pub max_fan2: u8,
    pub emit_windows_events: bool,
}

impl WatchdogConfig {
    pub fn for_daemon(
        interval_s: u64,
        critical_temp_c: f64,
        startup_no_sensor_grace_s: u64,
        park_fan1: u8,
        park_fan2: u8,
        max_fan1: u8,
        max_fan2: u8,
    ) -> Self {
        Self {
            interval: Duration::from_secs(interval_s.max(2)),
            critical_temp_c,
            recovery_margin_c: WATCHDOG_RECOVERY_MARGIN_C,
            stale_heartbeat: Duration::from_secs(WATCHDOG_STALE_HEARTBEAT_S),
            startup_no_sensor_grace: Duration::from_secs(startup_no_sensor_grace_s.max(5)),
            emergency_lock_timeout: Duration::from_millis(1500),
            startup_handshake_timeout: Duration::from_secs(10),
            initial_connect_attempts: 3,
            reconnect_backoff: Duration::from_secs(2),
            park_fan1,
            park_fan2,
            max_fan1,
            max_fan2,
            emit_windows_events: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WatchdogSnapshot {
    pub started_at: Instant,
    pub last_heartbeat: Instant,
    /// Strictly IntelMSR CPU package die temperature (ONLY from PawnIO).
    pub cpu_package_c: Option<f64>,
    /// Strictly NVML GPU die temperature.
    pub gpu_c: Option<f64>,
    /// Auxiliary chassis IR temperature (WMI `0x23[0]`).
    pub ir_c: Option<f64>,
    pub actual_fans: Option<(u8, u8)>,
    pub commanded_fans: Option<(u8, u8)>,
    pub desired_fans: Option<(u8, u8)>,
    pub sensors_ever_ok: bool,
}

impl WatchdogSnapshot {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            started_at: now,
            last_heartbeat: now,
            cpu_package_c: None,
            gpu_c: None,
            ir_c: None,
            actual_fans: None,
            commanded_fans: None,
            desired_fans: None,
            sensors_ever_ok: false,
        }
    }
}

impl Default for WatchdogSnapshot {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmergencyReason {
    CpuCritical,
    GpuCritical,
    MainLoopHeartbeatStale,
    StartupNoSensors,
    SensorsLost,
    FanStalled,
}

impl EmergencyReason {
    pub fn description(self) -> &'static str {
        match self {
            EmergencyReason::CpuCritical => "CPU kritik eşiği (>= critical_temp_c) aştı",
            EmergencyReason::GpuCritical => "GPU kritik eşiği (>= critical_temp_c) aştı",
            EmergencyReason::MainLoopHeartbeatStale => "Ana döngü heartbeat zaman aşımı",
            EmergencyReason::StartupNoSensors => {
                "Başlangıç bekleme süresi boyunca hiçbir birincil sıcaklık sensörü okunamadı"
            }
            EmergencyReason::SensorsLost => "Aktif sıcaklık sensörleri sonradan kayboldu",
            EmergencyReason::FanStalled => "Fan stall tespit edildi (sıcakken 0 RPM)",
        }
    }
}

#[derive(Clone)]
pub struct WatchdogShared {
    pub running: Arc<AtomicBool>,
    pub wmi_lock: Arc<Mutex<()>>,
    pub snapshot: Arc<Mutex<WatchdogSnapshot>>,
    pub emergency: Arc<AtomicBool>,
    pub trigger_count: Arc<AtomicU32>,
    pub origin: Instant,
    pub wd_last_healthy_beat_ms: Arc<AtomicU64>,
    pub wd_wmi_connected: Arc<AtomicBool>,
}

impl WatchdogShared {
    pub fn new(
        running: Arc<AtomicBool>,
        wmi_lock: Arc<Mutex<()>>,
        snapshot: Arc<Mutex<WatchdogSnapshot>>,
    ) -> Self {
        Self {
            running,
            wmi_lock,
            snapshot,
            emergency: Arc::new(AtomicBool::new(false)),
            trigger_count: Arc::new(AtomicU32::new(0)),
            origin: Instant::now(),
            wd_last_healthy_beat_ms: Arc::new(AtomicU64::new(0)),
            wd_wmi_connected: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn record_healthy_beat(&self) {
        let elapsed_ms = self.origin.elapsed().as_millis().min(u64::MAX as u128) as u64;
        self.wd_last_healthy_beat_ms
            .store(elapsed_ms, Ordering::SeqCst);
    }

    pub fn silence_duration(&self) -> Duration {
        let last_ms = self.wd_last_healthy_beat_ms.load(Ordering::SeqCst);
        let now_ms = self.origin.elapsed().as_millis().min(u64::MAX as u128) as u64;
        Duration::from_millis(now_ms.saturating_sub(last_ms))
    }
}

pub struct WatchdogHandle {
    join_handle: thread::JoinHandle<()>,
    shared: WatchdogShared,
}

impl WatchdogHandle {
    /// Returns `true` iff the watchdog thread is still alive AND has beaten with an active
    /// transport connection within `max_silence`.
    pub fn is_healthy(&self, max_silence: Duration) -> bool {
        !self.join_handle.is_finished() && self.shared.silence_duration() <= max_silence
    }

    pub fn join(self) -> thread::Result<()> {
        self.join_handle.join()
    }
}

fn fans_already_at_ceiling(snap: &WatchdogSnapshot, cfg: &WatchdogConfig) -> bool {
    let min_c1 = cfg.max_fan1.saturating_sub(WATCHDOG_CEILING_TOLERANCE);
    let min_c2 = cfg.max_fan2.saturating_sub(WATCHDOG_CEILING_TOLERANCE);
    match (snap.commanded_fans, snap.actual_fans) {
        (Some((c1, c2)), Some((a1, a2))) => {
            c1 >= min_c1 && c2 >= min_c2 && a1 >= min_c1 && a2 >= min_c2
        }
        _ => false,
    }
}

/// Computes the immediate `0x2E` fan handoff target used atomically after `0x27=0`.
/// Floored at `(park_fan1, park_fan2)` and capped at `(max_fan1, max_fan2)`.
pub fn compute_handoff_fans(snap: &WatchdogSnapshot, cfg: &WatchdogConfig) -> (u8, u8) {
    let (raw1, raw2) = snap
        .desired_fans
        .or(snap.commanded_fans)
        .unwrap_or((cfg.park_fan1, cfg.park_fan2));
    (
        raw1.clamp(cfg.park_fan1, cfg.max_fan1),
        raw2.clamp(cfg.park_fan2, cfg.max_fan2),
    )
}

/// Pure decision logic for a single watchdog evaluation tick.
pub fn evaluate_watchdog_tick(
    snap: &WatchdogSnapshot,
    cfg: &WatchdogConfig,
    now: Instant,
    stall_ticks: &mut u32,
) -> (Option<EmergencyReason>, bool) {
    let has_primary_die = snap.cpu_package_c.is_some() || snap.gpu_c.is_some();
    let heartbeat_stale = now.saturating_duration_since(snap.last_heartbeat) > cfg.stale_heartbeat;
    let startup_no_sensors = !snap.sensors_ever_ok
        && !has_primary_die
        && now.saturating_duration_since(snap.started_at) >= cfg.startup_no_sensor_grace;
    let sensors_lost = snap.sensors_ever_ok && !has_primary_die;

    let hot_cpu = snap
        .cpu_package_c
        .map(|t| t >= cfg.critical_temp_c)
        .unwrap_or(false);
    let hot_gpu = snap
        .gpu_c
        .map(|t| t >= cfg.critical_temp_c)
        .unwrap_or(false);

    let max_die_temp = match (snap.cpu_package_c, snap.gpu_c) {
        (Some(c), Some(g)) => Some(c.max(g)),
        (Some(c), None) => Some(c),
        (None, Some(g)) => Some(g),
        (None, None) => None,
    };
    let warm_for_stall = max_die_temp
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
        *stall_ticks = stall_ticks.saturating_add(1);
    } else {
        *stall_ticks = 0;
    }
    let fan_stalled = *stall_ticks >= 2;
    let at_ceiling = fans_already_at_ceiling(snap, cfg);

    // Non-thermal hard emergencies ALWAYS trigger regardless of current fan speed.
    let reason = if heartbeat_stale {
        Some(EmergencyReason::MainLoopHeartbeatStale)
    } else if startup_no_sensors {
        Some(EmergencyReason::StartupNoSensors)
    } else if sensors_lost {
        Some(EmergencyReason::SensorsLost)
    } else if fan_stalled {
        Some(EmergencyReason::FanStalled)
    } else if hot_cpu && !at_ceiling {
        Some(EmergencyReason::CpuCritical)
    } else if hot_gpu && !at_ceiling {
        Some(EmergencyReason::GpuCritical)
    } else {
        None
    };

    let recovery_temp = cfg.critical_temp_c - cfg.recovery_margin_c;
    let cpu_ok = snap
        .cpu_package_c
        .map(|t| t <= recovery_temp)
        .unwrap_or(true);
    let gpu_ok = snap.gpu_c.map(|t| t <= recovery_temp).unwrap_or(true);
    let can_recover = reason.is_none() && has_primary_die && cpu_ok && gpu_ok;

    (reason, can_recover)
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

fn try_lock_bounded<'a>(lock: &'a Mutex<()>, timeout: Duration) -> Option<MutexGuard<'a, ()>> {
    let start = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(g) => return Some(g),
            Err(std::sync::TryLockError::Poisoned(p)) => return Some(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if start.elapsed() >= timeout {
                    return None;
                }
                thread::sleep(Duration::from_millis(LOCK_POLL_MS));
            }
        }
    }
}

fn try_connect_available<B, F>(connect_fn: &F) -> Result<B, String>
where
    B: BiosTransport,
    F: Fn() -> Result<B, WmiError>,
{
    match connect_fn() {
        Ok(client) if client.hpq_available() => Ok(client),
        Ok(client) => Err(client
            .hpq_status_note()
            .unwrap_or("hpqBIntM erişilemedi")
            .to_string()),
        Err(e) => Err(e.0),
    }
}

/// Spawns the independent thermal watchdog thread with:
/// - synchronous startup handshake (daemon will NOT start unprotected if watchdog fails to init),
/// - periodic reconnect if transport drops at runtime,
/// - bidirectional heartbeat tracking (`WatchdogHandle::is_healthy`),
/// - bounded `wmi_lock` wait so a hung main thread can NEVER block emergency `0x27=1`.
pub fn spawn_watchdog_with_transport<B, F>(
    cfg: WatchdogConfig,
    shared: WatchdogShared,
    connect_fn: F,
) -> Result<WatchdogHandle, String>
where
    B: BiosTransport + 'static,
    F: Fn() -> Result<B, WmiError> + Send + 'static,
{
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
    let handshake_timeout = cfg.startup_handshake_timeout;
    let shared_for_thread = shared.clone();

    let join_handle = thread::spawn(move || {
        // Initial connection with bounded retry on watchdog's OWN COM apartment/transport.
        let mut last_err = String::new();
        let mut wmi_opt: Option<B> = None;
        let attempts = cfg.initial_connect_attempts.max(1);
        for attempt in 1..=attempts {
            match try_connect_available(&connect_fn) {
                Ok(client) => {
                    wmi_opt = Some(client);
                    break;
                }
                Err(e) => {
                    last_err = e;
                    tracing::warn!(
                        "Watchdog başlangıç bağlantısı başarısız ({attempt}/{attempts}): {last_err}"
                    );
                    if attempt < attempts {
                        interruptible_sleep(&shared_for_thread.running, cfg.reconnect_backoff);
                    }
                }
            }
        }

        if wmi_opt.is_none() {
            shared_for_thread
                .wd_wmi_connected
                .store(false, Ordering::SeqCst);
            let _ = ready_tx.send(Err(format!(
                "Watchdog başlangıç WMI bağlantısı kurulamadı: {last_err}"
            )));
            return;
        }

        shared_for_thread
            .wd_wmi_connected
            .store(true, Ordering::SeqCst);
        shared_for_thread.record_healthy_beat();
        let _ = ready_tx.send(Ok(()));

        let mut stall_ticks: u32 = 0;
        let mut emergency_applied = false;
        let mut emergency_event_logged = false;
        let mut last_reconnect_attempt = Instant::now();

        while shared_for_thread.running.load(Ordering::SeqCst) {
            interruptible_sleep(&shared_for_thread.running, cfg.interval);
            if !shared_for_thread.running.load(Ordering::SeqCst) {
                break;
            }

            if wmi_opt.is_none() && last_reconnect_attempt.elapsed() >= cfg.reconnect_backoff {
                last_reconnect_attempt = Instant::now();
                match try_connect_available(&connect_fn) {
                    Ok(client) => {
                        tracing::info!("Watchdog WMI bağlantısını başarıyla yeniden kurdu");
                        wmi_opt = Some(client);
                        shared_for_thread
                            .wd_wmi_connected
                            .store(true, Ordering::SeqCst);
                    }
                    Err(e) => {
                        tracing::warn!("Watchdog yeniden bağlanamadı: {e}");
                        shared_for_thread
                            .wd_wmi_connected
                            .store(false, Ordering::SeqCst);
                    }
                }
            }

            if wmi_opt.is_some() {
                shared_for_thread.record_healthy_beat();
            }

            let snap = match shared_for_thread.snapshot.lock() {
                Ok(s) => s.clone(),
                Err(p) => p.into_inner().clone(),
            };

            let (reason, can_recover) =
                evaluate_watchdog_tick(&snap, &cfg, Instant::now(), &mut stall_ticks);

            if let Some(why) = reason {
                // Signal main loop immediately so it stops overwriting fan commands while we act.
                shared_for_thread.emergency.store(true, Ordering::SeqCst);

                if !emergency_applied {
                    let msg = format!(
                        "Watchdog ACİL DURUM: {} | cpu={:?} gpu={:?} ir={:?} fans={:?} -> Max Fan (0x27=1)",
                        why.description(),
                        snap.cpu_package_c,
                        snap.gpu_c,
                        snap.ir_c,
                        snap.actual_fans
                    );
                    if !emergency_event_logged {
                        tracing::error!("{msg}");
                        if cfg.emit_windows_events {
                            log_windows_event(EventLevel::Error, EVENT_ID_WATCHDOG_EMERGENCY, &msg);
                        }
                        emergency_event_logged = true;
                        shared_for_thread
                            .trigger_count
                            .fetch_add(1, Ordering::SeqCst);
                    }

                    // Ensure we have an active transport immediately on emergency.
                    if wmi_opt.is_none() {
                        last_reconnect_attempt = Instant::now();
                        match try_connect_available(&connect_fn) {
                            Ok(client) => {
                                wmi_opt = Some(client);
                                shared_for_thread
                                    .wd_wmi_connected
                                    .store(true, Ordering::SeqCst);
                            }
                            Err(e) => {
                                tracing::error!("Watchdog acil yeniden bağlanma hatası: {e}");
                                continue;
                            }
                        }
                    }

                    // Non-blocking bounded wait: if main loop is hung holding `wmi_lock`,
                    // bypass the mutex and fire `0x27=1` directly via watchdog's OWN COM transport.
                    let _guard =
                        try_lock_bounded(&shared_for_thread.wmi_lock, cfg.emergency_lock_timeout);
                    if _guard.is_none() {
                        tracing::warn!(
                            "Watchdog: wmi_lock {} ms içinde alınamadı; bağımsız COM bağlantısıyla doğrudan 0x27=1 gönderiliyor",
                            cfg.emergency_lock_timeout.as_millis()
                        );
                    }

                    if let Some(client) = wmi_opt.as_ref() {
                        match client.set_max_fan(true) {
                            Ok(_) => {
                                emergency_applied = true;
                                shared_for_thread.record_healthy_beat();
                            }
                            Err(e) => {
                                tracing::error!(
                                    "Watchdog: 0x27 Max Fan açılamadı ({e}); güvenli BIOS Auto park deneniyor ve bağlantı yenilenecek"
                                );
                                let _ = client.restore_bios_auto_with_park(
                                    ThermalModeV1::Performance,
                                    cfg.park_fan1,
                                    cfg.park_fan2,
                                    cfg.max_fan1,
                                    cfg.max_fan2,
                                );
                                wmi_opt = None;
                                shared_for_thread
                                    .wd_wmi_connected
                                    .store(false, Ordering::SeqCst);
                            }
                        }
                    }
                }
            } else if emergency_applied && can_recover {
                // Never bypass lock when DISABLING Max Fan — defer cleanly if main loop is busy.
                let Some(_guard) =
                    try_lock_bounded(&shared_for_thread.wmi_lock, cfg.emergency_lock_timeout)
                else {
                    continue;
                };
                if let Some(client) = wmi_opt.as_ref() {
                    let recovery_temp = cfg.critical_temp_c - cfg.recovery_margin_c;
                    let (h1, h2) = compute_handoff_fans(&snap, &cfg);
                    match client.set_max_fan(false) {
                        Ok(_) => {
                            // Atomic handoff under the SAME `wmi_lock`: send 0x10 + 0x2E with
                            // zero gap so HP 8C99 EC never drops PWM between 0x27=0 and the
                            // next main-loop tick.
                            let ka_res = client.send_keepalive();
                            let fan_res = client.set_fan_levels(h1, h2, cfg.max_fan1, cfg.max_fan2);
                            if let Err(e) = &ka_res {
                                tracing::warn!("Watchdog devir 0x10 keep-alive hatası: {e}");
                            }
                            if let Err(e) = &fan_res {
                                tracing::warn!("Watchdog devir 0x2E ({h1}/{h2}) hatası: {e}");
                            }
                            tracing::info!(
                                "Watchdog normalleşti (<= {recovery_temp:.0}°C); 0x27=0 -> 0x10+0x2E {h1}00/{h2}00 RPM"
                            );
                            emergency_applied = false;
                            emergency_event_logged = false;
                            shared_for_thread.emergency.store(false, Ordering::SeqCst);
                            shared_for_thread.record_healthy_beat();
                        }
                        Err(e) => {
                            tracing::warn!(
                                "Watchdog: 0x27 Max Fan kapatılamadı ({e}); yeniden bağlanılacak"
                            );
                            wmi_opt = None;
                            shared_for_thread
                                .wd_wmi_connected
                                .store(false, Ordering::SeqCst);
                        }
                    }
                }
            }
        }
    });

    match ready_rx.recv_timeout(handshake_timeout) {
        Ok(Ok(())) => Ok(WatchdogHandle {
            join_handle,
            shared,
        }),
        Ok(Err(err)) => {
            shared.running.store(false, Ordering::SeqCst);
            let _ = join_handle.join();
            Err(err)
        }
        Err(_) => {
            shared.running.store(false, Ordering::SeqCst);
            let _ = join_handle.join();
            Err(format!(
                "Watchdog başlangıç handshake zaman aşımı ({} sn)",
                handshake_timeout.as_secs()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wmi_bios::BiosReply;
    use std::sync::atomic::AtomicUsize;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum MockOp {
        MaxFan(bool),
        KeepAlive,
        SetFans(u8, u8),
        RestoreAuto,
    }

    #[derive(Default)]
    struct MockState {
        max_fan_calls: Vec<bool>,
        ops: Vec<MockOp>,
        fail_next_max_fan: bool,
        restore_calls: usize,
    }

    struct MockBios {
        state: Arc<Mutex<MockState>>,
    }

    impl BiosTransport for MockBios {
        fn hpq_available(&self) -> bool {
            true
        }
        fn hpq_status_note(&self) -> Option<&str> {
            None
        }
        fn get_sensor_temp(&self, _index: u8) -> Result<BiosReply, WmiError> {
            Ok(BiosReply {
                return_code: 0,
                return_code_label: "OK".into(),
                data: vec![48, 0, 0, 0],
            })
        }
        fn send_keepalive(&self) -> Result<BiosReply, WmiError> {
            self.state.lock().unwrap().ops.push(MockOp::KeepAlive);
            Ok(BiosReply {
                return_code: 0,
                return_code_label: "OK".into(),
                data: vec![2, 0, 0, 0],
            })
        }
        fn set_fan_levels(
            &self,
            fan1: u8,
            fan2: u8,
            _max_fan1: u8,
            _max_fan2: u8,
        ) -> Result<BiosReply, WmiError> {
            self.state
                .lock()
                .unwrap()
                .ops
                .push(MockOp::SetFans(fan1, fan2));
            Ok(BiosReply {
                return_code: 0,
                return_code_label: "OK".into(),
                data: vec![],
            })
        }
        fn set_max_fan(&self, enabled: bool) -> Result<BiosReply, WmiError> {
            let mut st = self.state.lock().unwrap();
            if st.fail_next_max_fan {
                st.fail_next_max_fan = false;
                return Err(WmiError("simulated transient WMI failure".into()));
            }
            st.max_fan_calls.push(enabled);
            st.ops.push(MockOp::MaxFan(enabled));
            Ok(BiosReply {
                return_code: 0,
                return_code_label: "OK".into(),
                data: vec![],
            })
        }
        fn restore_bios_auto_with_park(
            &self,
            mode: ThermalModeV1,
            _park_fan1: u8,
            _park_fan2: u8,
            _max_fan1: u8,
            _max_fan2: u8,
        ) -> Result<([u8; 4], BiosReply), WmiError> {
            let mut st = self.state.lock().unwrap();
            st.restore_calls += 1;
            st.ops.push(MockOp::RestoreAuto);
            Ok((
                [0xFF, mode.as_v1_byte(), 1, 0],
                BiosReply {
                    return_code: 0,
                    return_code_label: "OK".into(),
                    data: vec![],
                },
            ))
        }
    }

    fn fast_cfg() -> WatchdogConfig {
        WatchdogConfig {
            interval: Duration::from_millis(30),
            critical_temp_c: 95.0,
            recovery_margin_c: 8.0,
            stale_heartbeat: Duration::from_secs(15),
            startup_no_sensor_grace: Duration::from_millis(80),
            emergency_lock_timeout: Duration::from_millis(50),
            startup_handshake_timeout: Duration::from_secs(2),
            initial_connect_attempts: 2,
            reconnect_backoff: Duration::from_millis(20),
            park_fan1: 26,
            park_fan2: 29,
            max_fan1: 58,
            max_fan2: 61,
            emit_windows_events: false,
        }
    }

    #[test]
    fn zero_sensors_at_startup_triggers_emergency_after_grace() {
        let cfg = fast_cfg();
        let now = Instant::now();
        let snap = WatchdogSnapshot {
            started_at: now,
            last_heartbeat: now,
            cpu_package_c: None,
            gpu_c: None,
            ir_c: None,
            actual_fans: None,
            commanded_fans: None,
            desired_fans: None,
            sensors_ever_ok: false,
        };
        let mut stall = 0;

        // Before grace period expires: do NOT trigger yet.
        let (r_early, _) =
            evaluate_watchdog_tick(&snap, &cfg, now + Duration::from_millis(40), &mut stall);
        assert_eq!(r_early, None);

        // Once grace expires: MUST trigger StartupNoSensors!
        let (r_late, _) =
            evaluate_watchdog_tick(&snap, &cfg, now + Duration::from_millis(120), &mut stall);
        assert_eq!(r_late, Some(EmergencyReason::StartupNoSensors));
    }

    #[test]
    fn startup_handshake_fails_on_persistent_error_and_recovers_on_transient() {
        let cfg = fast_cfg();
        let shared = WatchdogShared::new(
            Arc::new(AtomicBool::new(true)),
            Arc::new(Mutex::new(())),
            Arc::new(Mutex::new(WatchdogSnapshot::new())),
        );
        let res: Result<WatchdogHandle, String> =
            spawn_watchdog_with_transport(cfg.clone(), shared, || -> Result<MockBios, WmiError> {
                Err(WmiError("WMI unavailable".into()))
            });
        assert!(res.is_err());

        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_c = attempts.clone();
        let mock_state = Arc::new(Mutex::new(MockState::default()));
        let ms_c = mock_state.clone();
        let running = Arc::new(AtomicBool::new(true));
        let shared2 = WatchdogShared::new(
            running.clone(),
            Arc::new(Mutex::new(())),
            Arc::new(Mutex::new(WatchdogSnapshot::new())),
        );
        let handle = spawn_watchdog_with_transport(cfg, shared2, move || {
            if attempts_c.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(WmiError("transient boot error".into()))
            } else {
                Ok(MockBios {
                    state: ms_c.clone(),
                })
            }
        })
        .expect("transient 1st failure must recover on 2nd attempt");
        running.store(false, Ordering::SeqCst);
        let _ = handle.join();
    }

    #[test]
    fn watchdog_bypasses_hung_wmi_lock_for_emergency_max_fan() {
        let cfg = fast_cfg();
        let mock_state = Arc::new(Mutex::new(MockState::default()));
        let ms_c = mock_state.clone();
        let running = Arc::new(AtomicBool::new(true));
        let wmi_lock = Arc::new(Mutex::new(()));
        let mut snap = WatchdogSnapshot::new();
        snap.cpu_package_c = Some(98.0);
        snap.sensors_ever_ok = true;
        let snapshot = Arc::new(Mutex::new(snap));

        let shared = WatchdogShared::new(running.clone(), wmi_lock.clone(), snapshot);
        // Simulate a HUNG main thread holding `wmi_lock`!
        let _held_guard = wmi_lock.lock().unwrap();

        let handle = spawn_watchdog_with_transport(cfg, shared.clone(), move || {
            Ok(MockBios {
                state: ms_c.clone(),
            })
        })
        .unwrap();

        thread::sleep(Duration::from_millis(200));
        let calls = mock_state.lock().unwrap().max_fan_calls.clone();
        assert_eq!(
            calls,
            vec![true],
            "watchdog MUST fire 0x27=1 even when wmi_lock is held"
        );
        assert!(shared.emergency.load(Ordering::SeqCst));
        assert_eq!(shared.trigger_count.load(Ordering::SeqCst), 1);

        drop(_held_guard);
        running.store(false, Ordering::SeqCst);
        let _ = handle.join();
    }

    #[test]
    fn watchdog_reconnects_after_runtime_max_fan_failure() {
        let cfg = fast_cfg();
        let mock_state = Arc::new(Mutex::new(MockState {
            max_fan_calls: vec![],
            ops: vec![],
            fail_next_max_fan: true,
            restore_calls: 0,
        }));
        let ms_c = mock_state.clone();
        let connects = Arc::new(AtomicUsize::new(0));
        let connects_c = connects.clone();
        let running = Arc::new(AtomicBool::new(true));
        let mut snap = WatchdogSnapshot::new();
        snap.cpu_package_c = Some(97.0);
        snap.sensors_ever_ok = true;

        let shared = WatchdogShared::new(
            running.clone(),
            Arc::new(Mutex::new(())),
            Arc::new(Mutex::new(snap)),
        );
        let handle = spawn_watchdog_with_transport(cfg, shared, move || {
            connects_c.fetch_add(1, Ordering::SeqCst);
            Ok(MockBios {
                state: ms_c.clone(),
            })
        })
        .unwrap();

        thread::sleep(Duration::from_millis(220));
        let st = mock_state.lock().unwrap();
        assert!(st.restore_calls >= 1);
        assert_eq!(st.max_fan_calls, vec![true]);
        assert!(connects.load(Ordering::SeqCst) >= 2);
        drop(st);

        running.store(false, Ordering::SeqCst);
        let _ = handle.join();
    }

    #[test]
    fn degraded_cpu_mode_keeps_gpu_watchdog_active_without_false_no_sensor() {
        let cfg = fast_cfg();
        let now = Instant::now();
        let t1 = now + Duration::from_secs(60);
        let t2 = now + Duration::from_secs(61);
        let mut stall = 0;
        let cool_gpu_only = WatchdogSnapshot {
            started_at: now,
            last_heartbeat: t1,
            cpu_package_c: None,
            gpu_c: Some(50.0),
            ir_c: Some(48.0),
            actual_fans: Some((28, 31)),
            commanded_fans: Some((28, 31)),
            desired_fans: None,
            sensors_ever_ok: false,
        };
        let (r1, recover) = evaluate_watchdog_tick(&cool_gpu_only, &cfg, t1, &mut stall);
        assert_eq!(r1, None);
        assert!(recover);

        let mut hot_gpu = cool_gpu_only;
        hot_gpu.last_heartbeat = t2;
        hot_gpu.gpu_c = Some(96.0);
        let (r2, _) = evaluate_watchdog_tick(&hot_gpu, &cfg, t2, &mut stall);
        assert_eq!(r2, Some(EmergencyReason::GpuCritical));
    }

    #[test]
    fn watchdog_handle_reports_stale_heartbeat() {
        let cfg = fast_cfg();
        let mock_state = Arc::new(Mutex::new(MockState::default()));
        let ms_c = mock_state.clone();
        let running = Arc::new(AtomicBool::new(true));
        let shared = WatchdogShared::new(
            running.clone(),
            Arc::new(Mutex::new(())),
            Arc::new(Mutex::new(WatchdogSnapshot::new())),
        );
        let handle = spawn_watchdog_with_transport(cfg, shared.clone(), move || {
            Ok(MockBios {
                state: ms_c.clone(),
            })
        })
        .unwrap();

        assert!(handle.is_healthy(Duration::from_secs(1)));
        // Stop thread and wait briefly: is_healthy MUST become false!
        running.store(false, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(120));
        assert!(!handle.is_healthy(Duration::from_secs(1)));
        let _ = handle.join();
    }

    #[test]
    fn thermal_watchdog_skips_redundant_max_fan_when_already_at_ceiling() {
        let cfg = fast_cfg();
        let now = Instant::now();
        let mut stall = 0;

        let at_ceiling = WatchdogSnapshot {
            started_at: now,
            last_heartbeat: now,
            cpu_package_c: Some(96.0),
            gpu_c: Some(72.0),
            ir_c: Some(53.0),
            actual_fans: Some((57, 61)),
            commanded_fans: Some((58, 61)),
            desired_fans: Some((58, 61)),
            sensors_ever_ok: true,
        };
        assert_eq!(
            evaluate_watchdog_tick(&at_ceiling, &cfg, now, &mut stall).0,
            None,
            "should NOT toggle 0x27=1 when already running at hardware ceiling"
        );

        let mut dropped_actual = at_ceiling.clone();
        dropped_actual.actual_fans = Some((50, 53));
        assert_eq!(
            evaluate_watchdog_tick(&dropped_actual, &cfg, now, &mut stall).0,
            Some(EmergencyReason::CpuCritical),
            "must trigger 0x27=1 if actual RPM drops below ceiling while hot"
        );

        assert_eq!(
            evaluate_watchdog_tick(&at_ceiling, &cfg, now + Duration::from_secs(20), &mut stall).0,
            Some(EmergencyReason::MainLoopHeartbeatStale),
            "heartbeat stale must always trigger even at ceiling"
        );
    }

    #[test]
    fn watchdog_recovery_performs_atomic_keepalive_and_fan_handoff() {
        let cfg = fast_cfg();
        let mock_state = Arc::new(Mutex::new(MockState::default()));
        let ms_c = mock_state.clone();
        let running = Arc::new(AtomicBool::new(true));
        let mut snap = WatchdogSnapshot::new();
        snap.cpu_package_c = Some(97.0);
        snap.gpu_c = Some(72.0);
        snap.actual_fans = Some((40, 43));
        snap.commanded_fans = Some((40, 43));
        snap.desired_fans = Some((58, 61));
        snap.sensors_ever_ok = true;
        let snapshot = Arc::new(Mutex::new(snap));
        let snap_c = snapshot.clone();

        let shared = WatchdogShared::new(running.clone(), Arc::new(Mutex::new(())), snapshot);
        let handle = spawn_watchdog_with_transport(cfg, shared.clone(), move || {
            Ok(MockBios {
                state: ms_c.clone(),
            })
        })
        .unwrap();

        thread::sleep(Duration::from_millis(90));
        assert!(shared.emergency.load(Ordering::SeqCst));

        // Cool below recovery threshold (95 - 8 = 87 C).
        {
            let mut s = snap_c.lock().unwrap();
            s.last_heartbeat = Instant::now();
            s.cpu_package_c = Some(84.0);
            s.gpu_c = Some(60.0);
        }
        thread::sleep(Duration::from_millis(120));
        assert!(!shared.emergency.load(Ordering::SeqCst));

        let ops = mock_state.lock().unwrap().ops.clone();
        assert_eq!(
            ops,
            vec![
                MockOp::MaxFan(true),
                MockOp::MaxFan(false),
                MockOp::KeepAlive,
                MockOp::SetFans(58, 61),
            ],
            "0x27=0 must be followed immediately by 0x10 + 0x2E handoff"
        );

        running.store(false, Ordering::SeqCst);
        let _ = handle.join();
    }

    #[test]
    fn compute_handoff_fans_enforces_park_floor_and_hw_cap() {
        let cfg = fast_cfg();
        let mut snap = WatchdogSnapshot::new();
        snap.desired_fans = Some((18, 21));
        assert_eq!(compute_handoff_fans(&snap, &cfg), (26, 29));

        snap.desired_fans = Some((70, 75));
        assert_eq!(compute_handoff_fans(&snap, &cfg), (58, 61));

        snap.desired_fans = None;
        snap.commanded_fans = Some((45, 48));
        assert_eq!(compute_handoff_fans(&snap, &cfg), (45, 48));
    }
}
