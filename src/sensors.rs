use crate::wmi_bios::{AcpiThermalZone, BiosTransport, WmiClient};
use nvml_wrapper::enum_wrappers::device::TemperatureSensor;
use nvml_wrapper::Nvml;
use serde::Serialize;
use std::ffi::c_void;
use std::path::Path;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
    KEY_WOW64_64KEY,
};
use windows::Win32::System::IO::DeviceIoControl;

// Signed PawnIO IntelMSR module embedded directly into the executable
// (eliminates OmenCore's missing external `drivers\IntelMSR.bin` bug in portable mode).
const INTEL_MSR_MODULE: &[u8] = include_bytes!("../assets/IntelMSR.bin");

// PawnIO wire protocol (verified from PawnIOLib.h & Ohman src/win/Driver.cs:31-35)
const PAWNIO_DEVICE_PATH: &str = r"\\?\GLOBALROOT\Device\PawnIO";
const PAWNIO_DEVICE_TYPE: u32 = 41394u32 << 16;
const IOCTL_PIO_LOAD_BINARY: u32 = PAWNIO_DEVICE_TYPE | (0x821u32 << 2);
const IOCTL_PIO_EXECUTE_FN: u32 = PAWNIO_DEVICE_TYPE | (0x841u32 << 2);
const PAWNIO_FN_NAME_LEN: usize = 32;

// Intel SDM Vol. 4 MSR addresses (strictly READ-ONLY in victus-ctl)
const MSR_IA32_TEMPERATURE_TARGET: u64 = 0x1A2;
const MSR_IA32_PACKAGE_THERM_STATUS: u64 = 0x1B1;

#[derive(Debug, Clone, Serialize)]
pub struct PawnIoReading {
    pub cpu_package_temp_c: f64,
    pub tj_max_c: i32,
    pub throttle_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PawnIoDiagnostics {
    pub installed_version: Option<String>,
    pub meets_min_version_2_1_0: bool,
    pub device_opened: bool,
    pub module_loaded: bool,
    pub status_message: String,
    pub reading: Option<PawnIoReading>,
}

pub struct PawnIoSensor {
    handle: Option<HANDLE>,
    installed_version: Option<String>,
    meets_min_version: bool,
    module_loaded: bool,
    tj_max_c: i32,
    last_error: Option<String>,
}

impl PawnIoSensor {
    pub fn open_readonly() -> Self {
        let installed_version = read_pawnio_version();
        let meets_min_version = installed_version
            .as_deref()
            .map(version_ge_2_1_0)
            .unwrap_or(false);

        if installed_version.is_none() {
            return Self {
                handle: None,
                installed_version: None,
                meets_min_version: false,
                module_loaded: false,
                tj_max_c: 0,
                last_error: Some(
                    "PawnIO kurulu değil (önerilen: winget install --id namazso.PawnIO -e)".into(),
                ),
            };
        }

        let wide_path = HSTRING::from(PAWNIO_DEVICE_PATH);
        let handle_res = unsafe {
            CreateFileW(
                PCWSTR(wide_path.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        };

        let handle = match handle_res {
            Ok(h) if !h.is_invalid() => h,
            Err(e) => {
                let code = unsafe { GetLastError().0 };
                let hint = if code == 5 {
                    "Erişim reddedildi — Yönetici (Admin) PowerShell ile çalıştırın"
                } else {
                    "PawnIO cihazı açılamadı"
                };
                return Self {
                    handle: None,
                    installed_version,
                    meets_min_version,
                    module_loaded: false,
                    tj_max_c: 0,
                    last_error: Some(format!("{hint} (Win32={code}, {e})")),
                };
            }
            _ => {
                return Self {
                    handle: None,
                    installed_version,
                    meets_min_version,
                    module_loaded: false,
                    tj_max_c: 0,
                    last_error: Some("PawnIO geçersiz handle döndürdü".into()),
                };
            }
        };

        let mut returned = 0u32;
        let load_ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_PIO_LOAD_BINARY,
                Some(INTEL_MSR_MODULE.as_ptr().cast::<c_void>()),
                INTEL_MSR_MODULE.len() as u32,
                None,
                0,
                Some(&mut returned),
                None,
            )
            .is_ok()
        };

        if !load_ok {
            let code = unsafe { GetLastError().0 };
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Self {
                handle: None,
                installed_version,
                meets_min_version,
                module_loaded: false,
                tj_max_c: 0,
                last_error: Some(format!(
                    "PawnIO gömülü IntelMSR.bin modülünü reddetti (Win32={code})"
                )),
            };
        }

        Self {
            handle: Some(handle),
            installed_version,
            meets_min_version,
            module_loaded: true,
            tj_max_c: 0,
            last_error: None,
        }
    }

    pub fn is_active(&self) -> bool {
        self.module_loaded && self.handle.is_some()
    }

    pub fn diagnostics(&mut self) -> PawnIoDiagnostics {
        let reading = if self.module_loaded {
            match self.read_package_temp() {
                Ok(r) => Some(r),
                Err(msg) => {
                    self.last_error = Some(msg);
                    None
                }
            }
        } else {
            None
        };

        let status_message = if let Some(ref err) = self.last_error {
            err.clone()
        } else if !self.meets_min_version {
            format!(
                "Aktif (UYARI: sürüm {:?} < 2.1.0; winget ile 2.2.0 yükseltmesi önerilir)",
                self.installed_version
            )
        } else {
            "Aktif (IntelMSR salt-okunur)".into()
        };

        PawnIoDiagnostics {
            installed_version: self.installed_version.clone(),
            meets_min_version_2_1_0: self.meets_min_version,
            device_opened: self.handle.is_some(),
            module_loaded: self.module_loaded,
            status_message,
            reading,
        }
    }

    fn read_msr(&self, msr: u64) -> Result<u64, String> {
        let handle = self
            .handle
            .ok_or_else(|| "PawnIO handle kapalı".to_string())?;
        let mut in_buf = [0u8; PAWNIO_FN_NAME_LEN + 8];
        let fn_name = b"ioctl_read_msr";
        in_buf[..fn_name.len()].copy_from_slice(fn_name);
        in_buf[PAWNIO_FN_NAME_LEN..].copy_from_slice(&msr.to_le_bytes());

        let mut out_buf = [0u8; 8];
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_PIO_EXECUTE_FN,
                Some(in_buf.as_ptr().cast::<c_void>()),
                in_buf.len() as u32,
                Some(out_buf.as_mut_ptr().cast::<c_void>()),
                out_buf.len() as u32,
                Some(&mut returned),
                None,
            )
            .is_ok()
        };
        if !ok {
            let code = unsafe { GetLastError().0 };
            return Err(format!(
                "ioctl_read_msr(0x{msr:X}) başarısız (Win32={code})"
            ));
        }
        if returned < 8 {
            return Err(format!(
                "ioctl_read_msr(0x{msr:X}) eksik yanıt ({returned} bayt)"
            ));
        }
        Ok(u64::from_le_bytes(out_buf))
    }

    fn read_package_temp(&mut self) -> Result<PawnIoReading, String> {
        if self.tj_max_c == 0 {
            let v = self.read_msr(MSR_IA32_TEMPERATURE_TARGET)?;
            let tj = ((v >> 16) & 0xFF) as i32;
            self.tj_max_c = if tj == 0 { 100 } else { tj };
        }
        let status = self.read_msr(MSR_IA32_PACKAGE_THERM_STATUS)?;
        if (status & (1u64 << 31)) == 0 {
            return Err("IA32_PACKAGE_THERM_STATUS valid biti (bit 31) 0".into());
        }
        let delta = ((status >> 16) & 0x7F) as i32;
        let temp_c = (self.tj_max_c - delta) as f64;
        let throttle_reason = if (status & (1 << 0)) != 0 {
            Some("thermal".into())
        } else if (status & (1 << 2)) != 0 {
            Some("PROCHOT".into())
        } else if (status & (1 << 10)) != 0 {
            Some("power-limit".into())
        } else {
            None
        };
        Ok(PawnIoReading {
            cpu_package_temp_c: temp_c,
            tj_max_c: self.tj_max_c,
            throttle_reason,
        })
    }
}

impl Drop for PawnIoSensor {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct GpuReading {
    pub name: String,
    pub temp_c: f64,
    pub utilization_pct: Option<u32>,
    pub power_w: Option<f64>,
}

pub struct NvmlSensor {
    nvml: Option<Nvml>,
    init_error: Option<String>,
}

impl NvmlSensor {
    pub fn init() -> Self {
        match Nvml::init() {
            Ok(n) => Self {
                nvml: Some(n),
                init_error: None,
            },
            Err(e1) => {
                let fallback_path = Path::new(r"C:\Windows\System32\nvml.dll");
                match Nvml::builder().lib_path(fallback_path.as_os_str()).init() {
                    Ok(n) => Self {
                        nvml: Some(n),
                        init_error: None,
                    },
                    Err(e2) => Self {
                        nvml: None,
                        init_error: Some(format!("NVML yüklenemedi ({e1}; fallback: {e2})")),
                    },
                }
            }
        }
    }

    pub fn read(&self) -> (Option<GpuReading>, Option<String>) {
        let Some(ref nvml) = self.nvml else {
            return (None, self.init_error.clone());
        };
        let dev = match nvml.device_by_index(0) {
            Ok(d) => d,
            Err(e) => return (None, Some(format!("NVML device(0): {e}"))),
        };
        let name = dev.name().unwrap_or_else(|_| "NVIDIA GPU".into());
        let temp_c = match dev.temperature(TemperatureSensor::Gpu) {
            Ok(t) => t as f64,
            Err(e) => return (None, Some(format!("NVML temperature: {e}"))),
        };
        let utilization_pct = dev.utilization_rates().ok().map(|u| u.gpu);
        let power_w = dev.power_usage().ok().map(|mw| (mw as f64) / 1000.0);
        (
            Some(GpuReading {
                name,
                temp_c,
                utilization_pct,
                power_w,
            }),
            None,
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BatteryStatus {
    pub on_ac: bool,
    pub percent: Option<u8>,
    pub effective_floor_pct: u8,
}

pub fn read_battery_status(max_battery_drain_pct: u8) -> BatteryStatus {
    let mut sps = SYSTEM_POWER_STATUS::default();
    let ok = unsafe { GetSystemPowerStatus(&mut sps).is_ok() };
    let on_ac = if ok { sps.ACLineStatus == 1 } else { true };
    let percent = if ok && sps.BatteryLifePercent <= 100 {
        Some(sps.BatteryLifePercent)
    } else {
        None
    };
    BatteryStatus {
        on_ac,
        percent,
        effective_floor_pct: 100u8.saturating_sub(max_battery_drain_pct),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WmiSensorEntry {
    pub index: u8,
    pub name: &'static str,
    pub return_code: u32,
    pub temp_c: Option<u8>,
}

/// Strictly typed thermal measurements — secondary zones (PCH, IR, GPU) are NEVER
/// disguised as `cpu_package_c`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TypedTemperatures {
    /// IntelMSR CPU package die temperature (ONLY from PawnIO).
    pub cpu_package_c: Option<f64>,
    /// Dedicated GPU die temperature (ONLY from NVML).
    pub gpu_c: Option<f64>,
    /// Chassis / IR temperature from WMI `0x23[0]`.
    pub chassis_ir_c: Option<f64>,
    /// PCH temperature from WMI `0x23[2]` (diagnostic/auxiliary only; sits ~76-78 C at idle).
    pub pch_c: Option<f64>,
}

#[cfg(test)]
impl TypedTemperatures {
    pub fn has_primary_die_temp(&self) -> bool {
        self.cpu_package_c.is_some() || self.gpu_c.is_some()
    }

    pub fn has_any_temp(&self) -> bool {
        self.cpu_package_c.is_some()
            || self.gpu_c.is_some()
            || self.chassis_ir_c.is_some()
            || self.pch_c.is_some()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SensorSnapshot {
    pub pawnio: PawnIoDiagnostics,
    pub temps: TypedTemperatures,
    pub cpu_sensor_degraded: bool,
    pub cpu_source_label: String,
    pub gpu: Option<GpuReading>,
    pub gpu_error: Option<String>,
    pub wmi_sensors: Vec<WmiSensorEntry>,
    pub acpi_zones: Vec<AcpiThermalZone>,
    pub acpi_error: Option<String>,
    pub battery: BatteryStatus,
}

/// Maps raw sensor readings into strictly separated thermal channels.
/// PCH (`0x23[2]`), IR (`0x23[0]`), and GPU (`NVML`) NEVER populate `cpu_package_c`.
pub fn build_typed_temperatures(
    pawnio: &PawnIoDiagnostics,
    wmi_sensors: &[WmiSensorEntry],
    gpu: &Option<GpuReading>,
) -> TypedTemperatures {
    let cpu_package_c = pawnio.reading.as_ref().map(|r| r.cpu_package_temp_c);
    let gpu_c = gpu.as_ref().map(|g| g.temp_c);
    let chassis_ir_c = wmi_sensors
        .iter()
        .find(|s| s.index == 0)
        .and_then(|s| s.temp_c)
        .filter(|&t| t > 10 && t < 120)
        .map(|t| t as f64);
    let pch_c = wmi_sensors
        .iter()
        .find(|s| s.index == 2)
        .and_then(|s| s.temp_c)
        .filter(|&t| t > 10 && t < 120)
        .map(|t| t as f64);

    TypedTemperatures {
        cpu_package_c,
        gpu_c,
        chassis_ir_c,
        pch_c,
    }
}

pub struct SensorHub {
    pawnio: PawnIoSensor,
    nvml: NvmlSensor,
    fallback_warn_emitted: bool,
}

impl SensorHub {
    pub fn new() -> Self {
        Self {
            pawnio: PawnIoSensor::open_readonly(),
            nvml: NvmlSensor::init(),
            fallback_warn_emitted: false,
        }
    }

    pub fn is_pawnio_active(&self) -> bool {
        self.pawnio.is_active()
    }

    pub fn retry_pawnio_if_needed(&mut self) -> bool {
        if self.pawnio.is_active() {
            return true;
        }
        self.pawnio = PawnIoSensor::open_readonly();
        self.pawnio.is_active()
    }

    /// Lightweight polling path for the daemon loop:
    /// reads only WMI 0x23[0] (IR) and skips 0x23[1..=7] + stuck ACPI WQL query.
    /// Reads 0x23[2] (PCH) solely as auxiliary telemetry when PawnIO is unavailable.
    pub fn sample_daemon_fast(
        &mut self,
        wmi: Option<&dyn BiosTransport>,
        max_battery_drain_pct: u8,
        fallback_on_error: bool,
    ) -> SensorSnapshot {
        let pawnio = self.pawnio.diagnostics();
        let (gpu, gpu_error) = self.nvml.read();

        let mut wmi_sensors = Vec::new();
        if let Some(client) = wmi {
            if client.hpq_available() {
                if let Ok(rep) = client.get_sensor_temp(0) {
                    let temp_c = if rep.return_code == 0 {
                        rep.data.first().copied()
                    } else {
                        None
                    };
                    wmi_sensors.push(WmiSensorEntry {
                        index: 0,
                        name: wmi_sensor_name(0),
                        return_code: rep.return_code,
                        temp_c,
                    });
                }
                if pawnio.reading.is_none() && fallback_on_error {
                    if let Ok(rep) = client.get_sensor_temp(2) {
                        let temp_c = if rep.return_code == 0 {
                            rep.data.first().copied()
                        } else {
                            None
                        };
                        wmi_sensors.push(WmiSensorEntry {
                            index: 2,
                            name: wmi_sensor_name(2),
                            return_code: rep.return_code,
                            temp_c,
                        });
                    }
                }
            }
        }

        let temps = build_typed_temperatures(&pawnio, &wmi_sensors, &gpu);
        let (cpu_sensor_degraded, cpu_source_label) =
            self.evaluate_cpu_sensor_state(&pawnio, &temps);
        let battery = read_battery_status(max_battery_drain_pct);

        SensorSnapshot {
            pawnio,
            temps,
            cpu_sensor_degraded,
            cpu_source_label,
            gpu,
            gpu_error,
            wmi_sensors,
            acpi_zones: Vec::new(),
            acpi_error: None,
            battery,
        }
    }

    fn evaluate_cpu_sensor_state(
        &mut self,
        pawnio: &PawnIoDiagnostics,
        temps: &TypedTemperatures,
    ) -> (bool, String) {
        if temps.cpu_package_c.is_some() {
            if self.fallback_warn_emitted {
                tracing::info!("PawnIO IntelMSR sensörü tekrar aktif; CPU Degraded Mode sona erdi");
                self.fallback_warn_emitted = false;
            }
            (false, "PawnIO (IntelMSR package die)".into())
        } else {
            if !self.fallback_warn_emitted {
                tracing::warn!(
                    "PawnIO erişilemedi ({}); CPU Degraded Mode aktif (PCH/IR/GPU sıcaklığı CPU olarak kullanılmıyor)",
                    pawnio.status_message
                );
                self.fallback_warn_emitted = true;
            }
            (
                true,
                "YOK — CPU DEGRADED MODE (PawnIO erişilemez; PCH/IR/GPU ayrı tutulur)".into(),
            )
        }
    }

    pub fn sample(
        &mut self,
        wmi: Option<&WmiClient>,
        max_battery_drain_pct: u8,
        _fallback_on_error: bool,
    ) -> SensorSnapshot {
        let pawnio = self.pawnio.diagnostics();
        let (gpu, gpu_error) = self.nvml.read();

        let mut wmi_sensors = Vec::new();
        let mut acpi_zones = Vec::new();
        let mut acpi_error = None;

        if let Some(client) = wmi {
            if client.hpq_available() {
                for idx in 0u8..=7u8 {
                    let name = wmi_sensor_name(idx);
                    match client.get_sensor_temp(idx) {
                        Ok(rep) => {
                            let temp_c = if rep.return_code == 0 {
                                rep.data.first().copied()
                            } else {
                                None
                            };
                            wmi_sensors.push(WmiSensorEntry {
                                index: idx,
                                name,
                                return_code: rep.return_code,
                                temp_c,
                            });
                        }
                        Err(_) => {
                            wmi_sensors.push(WmiSensorEntry {
                                index: idx,
                                name,
                                return_code: u32::MAX,
                                temp_c: None,
                            });
                        }
                    }
                }
            }

            match client.read_acpi_thermal_zones() {
                Ok(z) => acpi_zones = z,
                Err(e) => acpi_error = Some(e.0),
            }
        }

        let temps = build_typed_temperatures(&pawnio, &wmi_sensors, &gpu);
        let (cpu_sensor_degraded, cpu_source_label) =
            self.evaluate_cpu_sensor_state(&pawnio, &temps);

        let battery = read_battery_status(max_battery_drain_pct);

        SensorSnapshot {
            pawnio,
            temps,
            cpu_sensor_degraded,
            cpu_source_label,
            gpu,
            gpu_error,
            wmi_sensors,
            acpi_zones,
            acpi_error,
            battery,
        }
    }
}

pub fn wmi_sensor_name(idx: u8) -> &'static str {
    match idx {
        0 => "IR / Chassis",
        1 => "Ambient",
        2 => "PCH",
        3 => "VR",
        4 => "NbAmbient",
        _ => "Unknown/Probe",
    }
}

fn read_pawnio_version() -> Option<String> {
    let subkey = HSTRING::from(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\PawnIO");
    let value_name = HSTRING::from("DisplayVersion");
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ | KEY_WOW64_64KEY,
            &mut hkey,
        )
        .is_err()
        {
            return None;
        }
        let mut buf = [0u16; 128];
        let mut size = (buf.len() * 2) as u32;
        let ok = RegQueryValueExW(
            hkey,
            PCWSTR(value_name.as_ptr()),
            None,
            None,
            Some(buf.as_mut_ptr().cast::<u8>()),
            Some(&mut size),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        if !ok || size < 2 {
            return None;
        }
        let len = (size as usize / 2).min(buf.len());
        let s = String::from_utf16_lossy(&buf[..len]);
        let trimmed = s.trim_end_matches('\0').trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }
}

fn version_ge_2_1_0(v: &str) -> bool {
    let mut parts = v.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);
    (major, minor, patch) >= (2, 1, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_pawnio() -> PawnIoDiagnostics {
        PawnIoDiagnostics {
            installed_version: None,
            meets_min_version_2_1_0: false,
            device_opened: false,
            module_loaded: false,
            status_message: "missing".into(),
            reading: None,
        }
    }

    #[test]
    fn pch_ir_gpu_never_masquerade_as_cpu_package_temp() {
        let wmi = vec![
            WmiSensorEntry {
                index: 0,
                name: "IR / Chassis",
                return_code: 0,
                temp_c: Some(51),
            },
            WmiSensorEntry {
                index: 2,
                name: "PCH",
                return_code: 0,
                temp_c: Some(78),
            },
        ];
        let gpu = Some(GpuReading {
            name: "RTX 4060".into(),
            temp_c: 52.0,
            utilization_pct: Some(5),
            power_w: Some(8.0),
        });

        let without_pawnio = build_typed_temperatures(&empty_pawnio(), &wmi, &gpu);
        assert_eq!(without_pawnio.cpu_package_c, None);
        assert_eq!(without_pawnio.gpu_c, Some(52.0));
        assert_eq!(without_pawnio.chassis_ir_c, Some(51.0));
        assert_eq!(without_pawnio.pch_c, Some(78.0));
        assert!(without_pawnio.has_primary_die_temp());

        let mut with_pawnio = empty_pawnio();
        with_pawnio.reading = Some(PawnIoReading {
            cpu_package_temp_c: 67.0,
            tj_max_c: 100,
            throttle_reason: None,
        });
        let full = build_typed_temperatures(&with_pawnio, &wmi, &gpu);
        assert_eq!(full.cpu_package_c, Some(67.0));
        assert_eq!(full.gpu_c, Some(52.0));
        assert_eq!(full.chassis_ir_c, Some(51.0));
        assert_eq!(full.pch_c, Some(78.0));

        let none_all = build_typed_temperatures(&empty_pawnio(), &[], &None);
        assert!(!none_all.has_primary_die_temp());
        assert!(!none_all.has_any_temp());
    }
}
