use serde::Serialize;
use std::ffi::c_void;
use std::fmt;
use windows::core::{IUnknown, Interface, BSTR, HSTRING, PCWSTR, VARIANT};
use windows::Win32::Foundation::{CloseHandle, HANDLE, RPC_E_CHANGED_MODE};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoInitializeSecurity, CoSetProxyBlanket, CoUninitialize,
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_AUTHN_LEVEL_DEFAULT, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayCreateVector, SafeArrayDestroy, SafeArrayGetElement,
    SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayUnaccessData,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::System::Variant::{VT_ARRAY, VT_UI1};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator, WBEM_E_TYPE_MISMATCH,
    WBEM_FLAG_FORWARD_ONLY, WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_GENERIC_FLAG_TYPE, WBEM_INFINITE,
};

const RPC_C_AUTHN_WINNT: u32 = 10;

const HP_SIGN: [u8; 4] = [0x53, 0x45, 0x43, 0x55]; // "SECU"
pub const CMD_DEFAULT: u32 = 0x20008;

// Read-only opcodes (used by `victus-ctl probe`).
pub const OP_GPU_POWER_GET: u32 = 0x21;
pub const OP_TEMP_GET: u32 = 0x23;
pub const OP_MAX_FAN_GET: u32 = 0x26;
pub const OP_SYSTEM_DATA_GET: u32 = 0x28;
pub const OP_POWER_DATA_GET: u32 = 0x2A;
pub const OP_FAN_TYPE_GET: u32 = 0x2C;
pub const OP_FAN_LEVEL_GET: u32 = 0x2D;
pub const OP_FAN_TABLE_GET: u32 = 0x2F;
pub const OP_OC_MONITOR: u32 = 0x35;
pub const OP_OC_GET: u32 = 0x36;

// Phase 2 verified write / keep-alive opcodes (all under CMD_DEFAULT = 0x20008).
// NOTE: Ohman's non-V1 mode byte (0x01) is intentionally excluded; only Policy V1 bytes are allowed.
pub const OP_KEEPALIVE_FAN_COUNT: u32 = 0x10;
pub const OP_THERMAL_MODE_SET: u32 = 0x1A;
pub const OP_GPU_POWER_SET: u32 = 0x22;
pub const OP_MAX_FAN_SET: u32 = 0x27;
pub const OP_POWER_LIMITS_SET: u32 = 0x29;
pub const OP_FAN_LEVEL_SET: u32 = 0x2E;

// Phase 4 isolated BIOS undervolt recovery opcode.
// STRICTLY isolated to `victus-ctl undervolt --confirm-bios-write`.
// NEVER imported or called by `daemon.rs` or `service.rs`.
pub const OP_OC_SET: u32 = 0x37;

// Thermal Policy V1 mode bytes (verified by 0x28 thermal_policy=1 & OGH PerformanceControlHelper.cs:2238-2257)
pub const MODE_V1_DEFAULT: u8 = 0x30;
pub const MODE_V1_PERFORMANCE: u8 = 0x31;
pub const MODE_V1_COOL: u8 = 0x50;

// Verified absolute hardware fan limits from 8C99 0x2F table (42 entries: 0, 18/21..=58/61).
// Enforced independently of user configuration in both config.rs and wmi_bios.rs.
pub const HW_MIN_ACTIVE_LEVEL: u8 = 18;
pub const HW_MAX_FAN1_LEVEL: u8 = 58;
pub const HW_MAX_FAN2_LEVEL: u8 = 61;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ThermalModeV1 {
    Default,
    Performance,
    Cool,
}

impl ThermalModeV1 {
    pub fn as_v1_byte(self) -> u8 {
        match self {
            ThermalModeV1::Default => MODE_V1_DEFAULT,
            ThermalModeV1::Performance => MODE_V1_PERFORMANCE,
            ThermalModeV1::Cool => MODE_V1_COOL,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ThermalModeV1::Default => "default",
            ThermalModeV1::Performance => "performance",
            ThermalModeV1::Cool => "cool",
        }
    }

    pub fn from_name(s: &str) -> Result<Self, WmiError> {
        match s.trim().to_ascii_lowercase().as_str() {
            "default" | "balanced" => Ok(ThermalModeV1::Default),
            "performance" => Ok(ThermalModeV1::Performance),
            "cool" => Ok(ThermalModeV1::Cool),
            other => Err(WmiError(format!(
                "Geçersiz Thermal Policy V1 modu: '{other}' (yalnızca: performance, default/balanced, cool)"
            ))),
        }
    }
}

#[derive(Debug)]
pub struct WmiError(pub String);

impl fmt::Display for WmiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WmiError {}

#[derive(Debug, Clone, Serialize)]
pub struct SystemInfo {
    pub manufacturer: String,
    pub product: String,
    pub board_version: String,
    pub bios_manufacturer: String,
    pub bios_version: String,
    pub bios_release_date: String,
    pub cpu_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AcpiThermalZone {
    pub instance_name: String,
    pub temp_c: f64,
    pub looks_stuck_27_9: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BiosReply {
    pub return_code: u32,
    pub return_code_label: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SystemDesignData {
    pub thermal_policy: u8,
    pub sw_fan_control: bool,
    pub two_byte_pl4: bool,
    pub default_pl4: u8,
    pub bios_oc_bit: bool,
    pub gpu_modes_mask: u8,
    pub default_concurrent_tdp: u8,
    pub raw_prefix: Vec<u8>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PowerDataDecoded {
    pub return_code: u32,
    pub return_code_label: String,
    pub pl4_w: Option<u8>,
    pub concurrent_tdp_w: Option<u8>,
    pub raw_prefix: Vec<u8>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GpuPowerState {
    pub ctgp: bool,
    pub ppab: bool,
    pub d_state: u8,
    pub gps_temp_c: u8,
    pub raw: Vec<u8>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FanTableEntry {
    pub fan1_level: u8,
    pub fan2_level: u8,
    pub noise_db: u8,
}

#[derive(Debug, Clone, Serialize)]
pub struct FanTable {
    pub fan_count: u8,
    pub entry_count: u8,
    pub entries: Vec<FanTableEntry>,
    pub raw_prefix: Vec<u8>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VoltageOffsetDecoded {
    pub sign_byte: u8,
    pub active_mv: i32,
    pub min_possible_mv: i32,
    pub max_possible_mv: u16,
}

pub fn validate_fan_level(
    label: &str,
    level: u8,
    configured_max: u8,
    hw_max: u8,
) -> Result<(), WmiError> {
    if (1..HW_MIN_ACTIVE_LEVEL).contains(&level) {
        return Err(WmiError(format!(
            "{label}={level} geçersiz: 1..={} (100..={} RPM) yasak (yalnızca 0 veya {HW_MIN_ACTIVE_LEVEL}..={})",
            HW_MIN_ACTIVE_LEVEL - 1,
            (HW_MIN_ACTIVE_LEVEL as u32 - 1) * 100,
            configured_max.min(hw_max)
        )));
    }
    if level > hw_max {
        return Err(WmiError(format!(
            "{label}={level} mutlak donanım üst sınırını ({hw_max}) aşıyor"
        )));
    }
    if level > configured_max {
        return Err(WmiError(format!(
            "{label}={level} yapılandırılmış üst sınırı ({configured_max}) aşıyor"
        )));
    }
    Ok(())
}

pub fn return_code_label(rc: u32) -> String {
    match rc {
        0 => "OK".into(),
        3 => "Unsupported / unknown command".into(),
        5 => "Invalid parameters (HPWMI_RET_INVALID_PARAMETERS)".into(),
        6 => "Unsupported OC control ID".into(),
        46 => "Fan write refused".into(),
        other => format!("Unknown (0x{other:X})"),
    }
}

pub fn is_process_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

pub fn hex_bytes(data: &[u8], max_len: usize) -> String {
    let take = data.len().min(max_len);
    data[..take]
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn decode_voltage_offset(data: &[u8]) -> Option<VoltageOffsetDecoded> {
    if data.len() < 9 {
        return None;
    }
    let sign_byte = data[2];
    let mag_active = u16::from_be_bytes([data[3], data[4]]) as i32;
    let active_mv = if sign_byte == 0 {
        -mag_active
    } else {
        mag_active
    };
    let min_mag = u16::from_be_bytes([data[5], data[6]]) as i32;
    let max_possible_mv = u16::from_be_bytes([data[7], data[8]]);
    Some(VoltageOffsetDecoded {
        sign_byte,
        active_mv,
        min_possible_mv: -min_mag,
        max_possible_mv,
    })
}

/// Builds the exact 128-byte OGH `0x20008 / 0x37` payload for `BIOS ID = 3`
/// (`HPIntelOCHelperBIOS.cs:446-461`).
/// Safety bounds: `-250 mV ..= 0 mV` (rejects positive overvolt and extreme typos).
pub fn build_undervolt_payload(offset_mv: i16) -> Result<[u8; 128], WmiError> {
    if offset_mv > 0 {
        return Err(WmiError(format!(
            "Pozitif voltaj ofseti (+{offset_mv} mV) güvenlik için reddedildi (yalnızca -250..=0 mV)"
        )));
    }
    if offset_mv < -250 {
        return Err(WmiError(format!(
            "Aşırı negatif ofset ({offset_mv} mV) güvenlik için reddedildi (yalnızca -250..=0 mV)"
        )));
    }
    let mut buf = [0u8; 128];
    buf[0] = 0x00;
    buf[1] = 0x03; // BIOS ID = 3 (combined Core/Cache voltage offset rail on 8C99)
    buf[2] = if offset_mv < 0 { 0x00 } else { 0x01 };
    let be = offset_mv.unsigned_abs().to_be_bytes();
    buf[3] = be[0];
    buf[4] = be[1];
    Ok(buf)
}

pub struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    pub fn init() -> Result<Self, WmiError> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let should_uninit = if hr.is_ok() {
            true
        } else if hr == RPC_E_CHANGED_MODE {
            false
        } else {
            return Err(WmiError(format!("CoInitializeEx failed: {hr:?}")));
        };

        // Ignore RPC_E_TOO_LATE if security was already initialized.
        let _ = unsafe {
            CoInitializeSecurity(
                None,
                -1,
                None,
                None,
                RPC_C_AUTHN_LEVEL_DEFAULT,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
                None,
            )
        };

        Ok(Self { should_uninit })
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// Mockable HP BIOS transport used by `daemon`, `watchdog`, and `sensors`.
/// Intentionally EXCLUDES `0x37` (`set_bios_voltage_offset`) so undervolt writes
/// remain compile-time isolated from background daemon/watchdog/service code.
pub trait BiosTransport {
    fn hpq_available(&self) -> bool;
    fn hpq_status_note(&self) -> Option<&str>;
    fn get_sensor_temp(&self, index: u8) -> Result<BiosReply, WmiError>;
    fn send_keepalive(&self) -> Result<BiosReply, WmiError>;
    fn set_fan_levels(
        &self,
        fan1: u8,
        fan2: u8,
        max_fan1: u8,
        max_fan2: u8,
    ) -> Result<BiosReply, WmiError>;
    fn set_max_fan(&self, enabled: bool) -> Result<BiosReply, WmiError>;
    fn restore_bios_auto_with_park(
        &self,
        mode: ThermalModeV1,
        park_fan1: u8,
        park_fan2: u8,
        max_fan1: u8,
        max_fan2: u8,
    ) -> Result<([u8; 4], BiosReply), WmiError>;
}

pub struct WmiClient {
    data_in_cls: Option<IWbemClassObject>,
    intm_cls: Option<IWbemClassObject>,
    cimv2: IWbemServices,
    root_wmi: Option<IWbemServices>,
    hpq_instance_path: Option<String>,
    hpq_init_error: Option<String>,
    // MUST be the last field: Rust drops fields in declaration order,
    // so COM proxies (`data_in_cls`, `intm_cls`, `cimv2`, `root_wmi`) must be released BEFORE `CoUninitialize()`.
    _com: ComGuard,
}

impl WmiClient {
    pub fn connect() -> Result<Self, WmiError> {
        let com = ComGuard::init()?;
        let cimv2 = connect_namespace(r"ROOT\CIMV2")?;

        let (root_wmi, hpq_instance_path, hpq_init_error, data_in_cls, intm_cls) =
            match connect_namespace(r"ROOT\WMI") {
                Ok(svc) => match find_hpq_instance_path(&svc) {
                    Ok(path) => {
                        let di = fetch_class_object(&svc, "hpqBDataIn").ok();
                        let im = fetch_class_object(&svc, "hpqBIntM").ok();
                        (Some(svc), Some(path), None, di, im)
                    }
                    Err(e) => (Some(svc), None, Some(e.0), None, None),
                },
                Err(e) => (None, None, Some(e.0), None, None),
            };

        Ok(Self {
            data_in_cls,
            intm_cls,
            cimv2,
            root_wmi,
            hpq_instance_path,
            hpq_init_error,
            _com: com,
        })
    }

    pub fn hpq_available(&self) -> bool {
        self.root_wmi.is_some() && self.hpq_instance_path.is_some()
    }

    pub fn hpq_status_note(&self) -> Option<&str> {
        self.hpq_init_error.as_deref()
    }

    pub fn read_system_info(&self) -> SystemInfo {
        let bb = query_first_object(
            &self.cimv2,
            "SELECT Manufacturer, Product, Version FROM Win32_BaseBoard",
        );
        let bios = query_first_object(
            &self.cimv2,
            "SELECT Manufacturer, SMBIOSBIOSVersion, ReleaseDate FROM Win32_BIOS",
        );
        let cpu = query_first_object(&self.cimv2, "SELECT Name FROM Win32_Processor");

        SystemInfo {
            manufacturer: bb
                .as_ref()
                .and_then(|o| get_string_prop(o, "Manufacturer"))
                .unwrap_or_else(|| "Unknown".into()),
            product: bb
                .as_ref()
                .and_then(|o| get_string_prop(o, "Product"))
                .unwrap_or_else(|| "Unknown".into()),
            board_version: bb
                .as_ref()
                .and_then(|o| get_string_prop(o, "Version"))
                .unwrap_or_else(|| "Unknown".into()),
            bios_manufacturer: bios
                .as_ref()
                .and_then(|o| get_string_prop(o, "Manufacturer"))
                .unwrap_or_else(|| "Unknown".into()),
            bios_version: bios
                .as_ref()
                .and_then(|o| get_string_prop(o, "SMBIOSBIOSVersion"))
                .unwrap_or_else(|| "Unknown".into()),
            bios_release_date: bios
                .as_ref()
                .and_then(|o| get_string_prop(o, "ReleaseDate"))
                .map(|s| s.chars().take(8).collect())
                .unwrap_or_else(|| "Unknown".into()),
            cpu_name: cpu
                .as_ref()
                .and_then(|o| get_string_prop(o, "Name"))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|| "Unknown".into()),
        }
    }

    pub fn read_acpi_thermal_zones(&self) -> Result<Vec<AcpiThermalZone>, WmiError> {
        let svc = self
            .root_wmi
            .as_ref()
            .ok_or_else(|| WmiError("ROOT\\WMI bağlantısı yok".into()))?;
        let objs = query_objects(
            svc,
            "SELECT InstanceName, CurrentTemperature FROM MSAcpi_ThermalZoneTemperature",
        )?;
        let mut zones = Vec::new();
        for o in objs {
            let instance_name = get_string_prop(&o, "InstanceName").unwrap_or_default();
            if let Some(dk) = get_u32_prop(&o, "CurrentTemperature") {
                let temp_c = (dk as f64) / 10.0 - 273.15;
                let temp_c = (temp_c * 10.0).round() / 10.0;
                zones.push(AcpiThermalZone {
                    instance_name,
                    temp_c,
                    looks_stuck_27_9: (temp_c - 27.9).abs() <= 0.3,
                });
            }
        }
        Ok(zones)
    }

    /// Read-only HP BIOS WMI mailbox call (`root\WMI\hpqBIntM`).
    /// Uses explicit `VT_UI4` (`u32`) parameters for BIOS F.15+ compatibility.
    pub fn invoke_bios_read(
        &self,
        command: u32,
        command_type: u32,
        in_data: &[u8],
        out_size: u32,
    ) -> Result<BiosReply, WmiError> {
        self.invoke_bios_raw(command, command_type, in_data, out_size)
    }

    /// Write HP BIOS WMI mailbox call (`out_size=4`, retries once with `out_size=0` on rc=5).
    pub fn invoke_bios_write(
        &self,
        command: u32,
        command_type: u32,
        in_data: &[u8],
    ) -> Result<BiosReply, WmiError> {
        let rep = self.invoke_bios_raw(command, command_type, in_data, 4)?;
        if rep.return_code == 5 {
            return self.invoke_bios_raw(command, command_type, in_data, 0);
        }
        Ok(rep)
    }

    fn invoke_bios_raw(
        &self,
        command: u32,
        command_type: u32,
        in_data: &[u8],
        out_size: u32,
    ) -> Result<BiosReply, WmiError> {
        let svc = self
            .root_wmi
            .as_ref()
            .ok_or_else(|| WmiError("ROOT\\WMI bağlantısı yok".into()))?;
        let inst_path = self.hpq_instance_path.as_deref().ok_or_else(|| {
            WmiError(
                self.hpq_init_error
                    .clone()
                    .unwrap_or_else(|| "hpqBIntM örneği bulunamadı".into()),
            )
        })?;

        let method_name = match out_size {
            0 => "hpqBIOSInt0",
            4 => "hpqBIOSInt4",
            128 => "hpqBIOSInt128",
            1024 => "hpqBIOSInt1024",
            4096 => "hpqBIOSInt4096",
            other => return Err(WmiError(format!("Desteklenmeyen out_size: {other}"))),
        };

        unsafe {
            let owned_data_in_cls;
            let data_in_cls = match self.data_in_cls.as_ref() {
                Some(c) => c,
                None => {
                    owned_data_in_cls = fetch_class_object(svc, "hpqBDataIn")?;
                    &owned_data_in_cls
                }
            };
            let data_in = data_in_cls
                .SpawnInstance(0)
                .map_err(|e| WmiError(format!("SpawnInstance(hpqBDataIn): {e}")))?;

            put_bytes_prop(&data_in, "Sign", &HP_SIGN)?;
            put_u32_prop(&data_in, "Command", command)?;
            put_u32_prop(&data_in, "CommandType", command_type)?;
            put_u32_prop(&data_in, "Size", in_data.len() as u32)?;
            if !in_data.is_empty() {
                put_bytes_prop(&data_in, "hpqBData", in_data)?;
            }

            let owned_intm_cls;
            let intm_cls = match self.intm_cls.as_ref() {
                Some(c) => c,
                None => {
                    owned_intm_cls = fetch_class_object(svc, "hpqBIntM")?;
                    &owned_intm_cls
                }
            };

            let mut in_params_cls: Option<IWbemClassObject> = None;
            intm_cls
                .GetMethod(
                    PCWSTR(HSTRING::from(method_name).as_ptr()),
                    0,
                    &mut in_params_cls,
                    std::ptr::null_mut(),
                )
                .map_err(|e| WmiError(format!("GetMethod({method_name}): {e}")))?;
            let in_params_cls =
                in_params_cls.ok_or_else(|| WmiError(format!("{method_name} in_params null")))?;
            let in_params = in_params_cls
                .SpawnInstance(0)
                .map_err(|e| WmiError(format!("SpawnInstance(in_params): {e}")))?;

            let var_in = make_unknown_variant(&data_in)?;
            in_params
                .Put(PCWSTR(HSTRING::from("InData").as_ptr()), 0, &var_in, 0)
                .map_err(|e| WmiError(format!("Put(InData): {e}")))?;

            let mut out_params: Option<IWbemClassObject> = None;
            svc.ExecMethod(
                &BSTR::from(inst_path),
                &BSTR::from(method_name),
                WBEM_GENERIC_FLAG_TYPE(0),
                None,
                &in_params,
                Some(&mut out_params),
                None,
            )
            .map_err(|e| WmiError(format!("ExecMethod({method_name}): {e}")))?;

            let out_params =
                out_params.ok_or_else(|| WmiError("ExecMethod OutParams null".into()))?;
            let mut out_var = VARIANT::default();
            out_params
                .Get(
                    PCWSTR(HSTRING::from("OutData").as_ptr()),
                    0,
                    &mut out_var,
                    None,
                    None,
                )
                .map_err(|e| WmiError(format!("Get(OutData): {e}")))?;

            let unk = IUnknown::try_from(&out_var)
                .map_err(|e| WmiError(format!("OutData -> IUnknown: {e}")))?;
            let out_obj: IWbemClassObject = unk
                .cast()
                .map_err(|e| WmiError(format!("Cast OutData->IWbemClassObject: {e}")))?;

            let rc = get_u32_prop(&out_obj, "rwReturnCode").unwrap_or(u32::MAX);
            let data = if out_size > 0 {
                get_bytes_prop(&out_obj, "Data").unwrap_or_default()
            } else {
                Vec::new()
            };

            Ok(BiosReply {
                return_code: rc,
                return_code_label: return_code_label(rc),
                data,
            })
        }
    }

    pub fn get_system_design_data(&self) -> Result<SystemDesignData, WmiError> {
        let rep = self.invoke_bios_read(CMD_DEFAULT, OP_SYSTEM_DATA_GET, &[0, 0, 0, 0], 128)?;
        if rep.return_code != 0 {
            return Err(WmiError(format!(
                "0x28 rwReturnCode={} ({})",
                rep.return_code, rep.return_code_label
            )));
        }
        let d = &rep.data;
        if d.len() < 9 {
            return Err(WmiError(format!("0x28 beklenmeyen boyut: {}", d.len())));
        }
        Ok(SystemDesignData {
            thermal_policy: d[3],
            sw_fan_control: (d[4] & 0x01) != 0,
            two_byte_pl4: (d[4] & 0x10) != 0,
            default_pl4: d[5],
            bios_oc_bit: (d[6] & 0x01) != 0,
            gpu_modes_mask: d[7],
            default_concurrent_tdp: d[8],
            raw_prefix: d.iter().take(16).copied().collect(),
        })
    }

    pub fn get_gpu_power(&self) -> Result<GpuPowerState, WmiError> {
        let rep = self.invoke_bios_read(CMD_DEFAULT, OP_GPU_POWER_GET, &[0, 0, 0, 0], 4)?;
        if rep.return_code != 0 {
            return Err(WmiError(format!(
                "0x21 rwReturnCode={} ({})",
                rep.return_code, rep.return_code_label
            )));
        }
        let d = &rep.data;
        Ok(GpuPowerState {
            ctgp: d.first().copied().unwrap_or(0) != 0,
            ppab: d.get(1).copied().unwrap_or(0) != 0,
            d_state: d.get(2).copied().unwrap_or(0),
            gps_temp_c: d.get(3).copied().unwrap_or(0),
            raw: d.iter().take(4).copied().collect(),
        })
    }

    pub fn get_power_data(&self) -> Result<BiosReply, WmiError> {
        let rep = self.invoke_bios_read(CMD_DEFAULT, OP_POWER_DATA_GET, &[], 128)?;
        if rep.return_code == 5 {
            return self.invoke_bios_read(CMD_DEFAULT, OP_POWER_DATA_GET, &[0, 0, 0, 0], 128);
        }
        Ok(rep)
    }

    pub fn get_power_data_decoded(&self) -> Result<PowerDataDecoded, WmiError> {
        let rep = self.get_power_data()?;
        let pl4_w = if rep.return_code == 0 {
            rep.data.get(6).copied().filter(|&v| v != 0xFF)
        } else {
            None
        };
        let concurrent_tdp_w = if rep.return_code == 0 {
            rep.data.get(7).copied().filter(|&v| v != 0xFF)
        } else {
            None
        };
        Ok(PowerDataDecoded {
            return_code: rep.return_code,
            return_code_label: rep.return_code_label,
            pl4_w,
            concurrent_tdp_w,
            raw_prefix: rep.data.iter().take(16).copied().collect(),
        })
    }

    pub fn get_max_fan(&self) -> Result<bool, WmiError> {
        let rep = self.invoke_bios_read(CMD_DEFAULT, OP_MAX_FAN_GET, &[0, 0, 0, 0], 4)?;
        if rep.return_code != 0 {
            return Err(WmiError(format!(
                "0x26 rwReturnCode={} ({})",
                rep.return_code, rep.return_code_label
            )));
        }
        Ok(rep.data.first().copied().unwrap_or(0) != 0)
    }

    pub fn get_fan_types(&self) -> Result<BiosReply, WmiError> {
        self.invoke_bios_read(CMD_DEFAULT, OP_FAN_TYPE_GET, &[0, 0, 0, 0], 128)
    }

    pub fn get_fan_levels(&self) -> Result<(u8, u8), WmiError> {
        let rep = self.invoke_bios_read(CMD_DEFAULT, OP_FAN_LEVEL_GET, &[0, 0, 0, 0], 128)?;
        if rep.return_code != 0 {
            return Err(WmiError(format!(
                "0x2D rwReturnCode={} ({})",
                rep.return_code, rep.return_code_label
            )));
        }
        Ok((
            rep.data.first().copied().unwrap_or(0),
            rep.data.get(1).copied().unwrap_or(0),
        ))
    }

    pub fn get_fan_table(&self) -> Result<FanTable, WmiError> {
        let rep = self.invoke_bios_read(CMD_DEFAULT, OP_FAN_TABLE_GET, &[0, 0, 0, 0], 128)?;
        if rep.return_code != 0 {
            return Err(WmiError(format!(
                "0x2F rwReturnCode={} ({})",
                rep.return_code, rep.return_code_label
            )));
        }
        let d = &rep.data;
        let fan_count = d.first().copied().unwrap_or(0);
        let entry_count = d.get(1).copied().unwrap_or(0);
        let mut entries = Vec::new();
        for i in 0..(entry_count as usize) {
            let base = 2 + i * 3;
            if base + 2 < d.len() {
                entries.push(FanTableEntry {
                    fan1_level: d[base],
                    fan2_level: d[base + 1],
                    noise_db: d[base + 2],
                });
            }
        }
        Ok(FanTable {
            fan_count,
            entry_count,
            entries,
            raw_prefix: d.iter().take(48).copied().collect(),
        })
    }

    pub fn get_sensor_temp(&self, index: u8) -> Result<BiosReply, WmiError> {
        self.invoke_bios_read(CMD_DEFAULT, OP_TEMP_GET, &[index, 0, 0, 0], 4)
    }

    pub fn get_bios_oc_monitor(&self, oc_id: u16) -> Result<BiosReply, WmiError> {
        let be = oc_id.to_be_bytes();
        self.invoke_bios_read(CMD_DEFAULT, OP_OC_MONITOR, &[be[0], be[1], 0, 0], 128)
    }

    pub fn get_bios_oc_control(&self, oc_id: u16) -> Result<BiosReply, WmiError> {
        let be = oc_id.to_be_bytes();
        self.invoke_bios_read(CMD_DEFAULT, OP_OC_GET, &[be[0], be[1], 0, 0], 128)
    }

    // --- Phase 2 controlled write / keep-alive operations ---

    pub fn send_keepalive(&self) -> Result<BiosReply, WmiError> {
        let rep = self.invoke_bios_read(CMD_DEFAULT, OP_KEEPALIVE_FAN_COUNT, &[0, 0, 0, 0], 4)?;
        if rep.return_code != 0 {
            return Err(WmiError(format!(
                "0x10 keep-alive başarısız: rc={} ({})",
                rep.return_code, rep.return_code_label
            )));
        }
        Ok(rep)
    }

    pub fn set_thermal_mode_v1(
        &self,
        mode: ThermalModeV1,
        fan_control_by_bios: bool,
    ) -> Result<([u8; 4], BiosReply), WmiError> {
        let sd = self.get_system_design_data()?;
        if sd.thermal_policy != 1 {
            return Err(WmiError(format!(
                "Beklenen Thermal Policy V1 yerine V{} döndü; güvenlik için yazma iptal edildi",
                sd.thermal_policy
            )));
        }
        let payload = [0xFF, mode.as_v1_byte(), u8::from(fan_control_by_bios), 0x00];
        let rep = self.invoke_bios_write(CMD_DEFAULT, OP_THERMAL_MODE_SET, &payload)?;
        if rep.return_code != 0 {
            return Err(WmiError(format!(
                "0x1A SetFanMode({:?}, bios_auto={fan_control_by_bios}) başarısız: rc={} ({})",
                mode, rep.return_code, rep.return_code_label
            )));
        }
        Ok((payload, rep))
    }

    pub fn set_gpu_power(
        &self,
        ctgp: bool,
        ppab: bool,
        d_state: u8,
        gps_temp_c: u8,
    ) -> Result<([u8; 4], BiosReply), WmiError> {
        if !(1..=5).contains(&d_state) {
            return Err(WmiError(format!(
                "Geçersiz GPU d_state={d_state} (1..=5 aralığında olmalıdır)"
            )));
        }
        if !(70..=87).contains(&gps_temp_c) {
            return Err(WmiError(format!(
                "Geçersiz GPU gps_temp_c={gps_temp_c} (70..=87 °C aralığında olmalıdır)"
            )));
        }
        let payload = [u8::from(ctgp), u8::from(ppab), d_state, gps_temp_c];
        let rep = self.invoke_bios_write(CMD_DEFAULT, OP_GPU_POWER_SET, &payload)?;
        if rep.return_code != 0 {
            return Err(WmiError(format!(
                "0x22 SetGpuPower başarısız: rc={} ({})",
                rep.return_code, rep.return_code_label
            )));
        }
        Ok((payload, rep))
    }

    pub fn set_smart_performance_gain(
        &self,
        gain_w: u8,
    ) -> Result<(u8, u8, [u8; 4], BiosReply), WmiError> {
        if gain_w > 15 {
            return Err(WmiError(format!(
                "Smart Performance Gain={gain_w} W geçersiz (0..=15 W aralığında olmalıdır)"
            )));
        }
        let sd = self.get_system_design_data()?;
        if sd.two_byte_pl4 {
            return Err(WmiError(
                "2-byte PL4 bayrağı aktif; 4-bayt 0x29 formatı güvenlik için reddedildi".into(),
            ));
        }
        if sd.default_concurrent_tdp == 0 || sd.default_concurrent_tdp > 100 {
            return Err(WmiError(format!(
                "0x28 default_concurrent_tdp={} W beklenmedik; yazma reddedildi",
                sd.default_concurrent_tdp
            )));
        }
        let base = sd.default_concurrent_tdp;
        let target = base.saturating_add(gain_w);
        let payload = [0xFF, 0xFF, 0xFF, target];
        let rep = self.invoke_bios_write(CMD_DEFAULT, OP_POWER_LIMITS_SET, &payload)?;
        if rep.return_code != 0 {
            return Err(WmiError(format!(
                "0x29 SetConcurrentTdp({target} W) başarısız: rc={} ({})",
                rep.return_code, rep.return_code_label
            )));
        }
        Ok((base, target, payload, rep))
    }

    pub fn set_max_fan(&self, enabled: bool) -> Result<BiosReply, WmiError> {
        let mut rep = self.invoke_bios_write(CMD_DEFAULT, OP_MAX_FAN_SET, &[u8::from(enabled)])?;
        if rep.return_code == 5 {
            rep =
                self.invoke_bios_write(CMD_DEFAULT, OP_MAX_FAN_SET, &[u8::from(enabled), 0, 0, 0])?;
        }
        if rep.return_code != 0 {
            return Err(WmiError(format!(
                "0x27 SetMaxFan({enabled}) başarısız: rc={} ({})",
                rep.return_code, rep.return_code_label
            )));
        }
        Ok(rep)
    }

    pub fn set_fan_levels(
        &self,
        fan1: u8,
        fan2: u8,
        max_fan1: u8,
        max_fan2: u8,
    ) -> Result<BiosReply, WmiError> {
        validate_fan_level("fan1", fan1, max_fan1, HW_MAX_FAN1_LEVEL)?;
        validate_fan_level("fan2", fan2, max_fan2, HW_MAX_FAN2_LEVEL)?;
        let mut buf = [0u8; 128];
        buf[0] = fan1;
        buf[1] = fan2;
        let rep = self.invoke_bios_write(CMD_DEFAULT, OP_FAN_LEVEL_SET, &buf)?;
        if rep.return_code != 0 {
            return Err(WmiError(format!(
                "0x2E SetFanLevel({fan1}, {fan2}) başarısız: rc={} ({})",
                rep.return_code, rep.return_code_label
            )));
        }
        Ok(rep)
    }

    pub fn restore_bios_auto_with_park(
        &self,
        mode: ThermalModeV1,
        park_fan1: u8,
        park_fan2: u8,
        max_fan1: u8,
        max_fan2: u8,
    ) -> Result<([u8; 4], BiosReply), WmiError> {
        let _ = self.set_max_fan(false);
        self.set_fan_levels(park_fan1, park_fan2, max_fan1, max_fan2)?;
        self.set_thermal_mode_v1(mode, true)
    }

    /// Isolated BIOS undervolt write (`0x20008 / 0x37`).
    /// ONLY callable from explicit `victus-ctl undervolt --confirm-bios-write`.
    /// NEVER call from daemon or service loops.
    pub fn set_bios_voltage_offset(
        &self,
        offset_mv: i16,
    ) -> Result<([u8; 128], BiosReply), WmiError> {
        let payload = build_undervolt_payload(offset_mv)?;
        let cap = self.get_bios_oc_monitor(0)?;
        if cap.return_code != 0 {
            return Err(WmiError(format!(
                "0x35 ID=0 yetenek kontrolü başarısız: rc={} ({})",
                cap.return_code, cap.return_code_label
            )));
        }
        let flag = cap.data.get(2).copied().unwrap_or(0);
        if flag != 1 && flag != 2 {
            return Err(WmiError(format!(
                "BIOS OC/Undervolt desteklenmiyor (0x35 ID=0 data[2]={flag})"
            )));
        }
        let current = self.get_bios_oc_control(3)?;
        if current.return_code != 0 {
            return Err(WmiError(format!(
                "0x36 ID=3 ön okuma başarısız: rc={} ({})",
                current.return_code, current.return_code_label
            )));
        }
        let rep = self.invoke_bios_write(CMD_DEFAULT, OP_OC_SET, &payload)?;
        if rep.return_code != 0 {
            return Err(WmiError(format!(
                "0x37 BIOS voltage offset ({offset_mv} mV) yazma başarısız: rc={} ({})",
                rep.return_code, rep.return_code_label
            )));
        }
        Ok((payload, rep))
    }
}

impl BiosTransport for WmiClient {
    fn hpq_available(&self) -> bool {
        WmiClient::hpq_available(self)
    }

    fn hpq_status_note(&self) -> Option<&str> {
        WmiClient::hpq_status_note(self)
    }

    fn get_sensor_temp(&self, index: u8) -> Result<BiosReply, WmiError> {
        WmiClient::get_sensor_temp(self, index)
    }

    fn send_keepalive(&self) -> Result<BiosReply, WmiError> {
        WmiClient::send_keepalive(self)
    }

    fn set_fan_levels(
        &self,
        fan1: u8,
        fan2: u8,
        max_fan1: u8,
        max_fan2: u8,
    ) -> Result<BiosReply, WmiError> {
        WmiClient::set_fan_levels(self, fan1, fan2, max_fan1, max_fan2)
    }

    fn set_max_fan(&self, enabled: bool) -> Result<BiosReply, WmiError> {
        WmiClient::set_max_fan(self, enabled)
    }

    fn restore_bios_auto_with_park(
        &self,
        mode: ThermalModeV1,
        park_fan1: u8,
        park_fan2: u8,
        max_fan1: u8,
        max_fan2: u8,
    ) -> Result<([u8; 4], BiosReply), WmiError> {
        WmiClient::restore_bios_auto_with_park(self, mode, park_fan1, park_fan2, max_fan1, max_fan2)
    }
}

fn fetch_class_object(svc: &IWbemServices, class_name: &str) -> Result<IWbemClassObject, WmiError> {
    unsafe {
        let mut cls: Option<IWbemClassObject> = None;
        svc.GetObject(
            &BSTR::from(class_name),
            WBEM_GENERIC_FLAG_TYPE(0),
            None,
            Some(&mut cls),
            None,
        )
        .map_err(|e| WmiError(format!("GetObject({class_name}): {e}")))?;
        cls.ok_or_else(|| WmiError(format!("{class_name} null")))
    }
}

fn connect_namespace(ns: &str) -> Result<IWbemServices, WmiError> {
    unsafe {
        let locator: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| WmiError(format!("CoCreateInstance(WbemLocator): {e}")))?;
        let svc = locator
            .ConnectServer(
                &BSTR::from(ns),
                &BSTR::new(),
                &BSTR::new(),
                &BSTR::new(),
                0,
                &BSTR::new(),
                None,
            )
            .map_err(|e| WmiError(format!("ConnectServer({ns}): {e}")))?;
        CoSetProxyBlanket(
            &svc,
            RPC_C_AUTHN_WINNT,
            0,
            None,
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        )
        .map_err(|e| WmiError(format!("CoSetProxyBlanket({ns}): {e}")))?;
        Ok(svc)
    }
}

fn query_objects(svc: &IWbemServices, wql: &str) -> Result<Vec<IWbemClassObject>, WmiError> {
    unsafe {
        let enumerator = svc
            .ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from(wql),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
            .map_err(|e| WmiError(format!("ExecQuery({wql}): {e}")))?;

        let mut out = Vec::new();
        loop {
            let mut objs: [Option<IWbemClassObject>; 1] = [None];
            let mut returned = 0u32;
            let hr = enumerator.Next(WBEM_INFINITE, &mut objs, &mut returned);
            if returned == 0 || hr.is_err() {
                break;
            }
            if let Some(o) = objs[0].take() {
                out.push(o);
            }
        }
        Ok(out)
    }
}

fn query_first_object(svc: &IWbemServices, wql: &str) -> Option<IWbemClassObject> {
    query_objects(svc, wql).ok()?.into_iter().next()
}

fn find_hpq_instance_path(svc: &IWbemServices) -> Result<String, WmiError> {
    let objs = query_objects(svc, "SELECT __RELPATH FROM hpqBIntM")?;
    for o in objs {
        if let Some(p) = get_string_prop(&o, "__RELPATH") {
            if !p.is_empty() {
                return Ok(p);
            }
        }
    }
    Err(WmiError(
        "hpqBIntM örneği bulunamadı (Yönetici/Admin yetkisi gerekli olabilir)".into(),
    ))
}

unsafe fn put_u32_prop(obj: &IWbemClassObject, name: &str, value: u32) -> Result<(), WmiError> {
    let v = VARIANT::from(value);
    let res = obj.Put(PCWSTR(HSTRING::from(name).as_ptr()), 0, &v, 0);
    if let Err(e) = res {
        if e.code().0 == WBEM_E_TYPE_MISMATCH.0 {
            // Fallback only if WMI schema rejects VT_UI4.
            let vi = VARIANT::from(value as i32);
            return obj
                .Put(PCWSTR(HSTRING::from(name).as_ptr()), 0, &vi, 0)
                .map_err(|e2| WmiError(format!("Put({name}, VT_I4): {e2}")));
        }
        return Err(WmiError(format!("Put({name}, VT_UI4): {e}")));
    }
    Ok(())
}

#[repr(C)]
struct RawVariantLayout {
    vt: u16,
    w_reserved1: u16,
    w_reserved2: u16,
    w_reserved3: u16,
    data_ptr: *mut c_void,
    pad: u64,
}

unsafe fn put_bytes_prop(obj: &IWbemClassObject, name: &str, bytes: &[u8]) -> Result<(), WmiError> {
    let sa = SafeArrayCreateVector(VT_UI1, 0, bytes.len() as u32);
    if sa.is_null() {
        return Err(WmiError(format!("SafeArrayCreateVector({name}) failed")));
    }
    let mut ptr: *mut c_void = std::ptr::null_mut();
    if let Err(e) = SafeArrayAccessData(sa, &mut ptr) {
        let _ = SafeArrayDestroy(sa);
        return Err(WmiError(format!("SafeArrayAccessData({name}): {e}")));
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
    let _ = SafeArrayUnaccessData(sa);

    let raw = RawVariantLayout {
        vt: (VT_ARRAY | VT_UI1).0,
        w_reserved1: 0,
        w_reserved2: 0,
        w_reserved3: 0,
        data_ptr: sa.cast::<c_void>(),
        pad: 0,
    };
    let v: VARIANT = std::mem::transmute(raw);
    obj.Put(PCWSTR(HSTRING::from(name).as_ptr()), 0, &v, 0)
        .map_err(|e| WmiError(format!("Put({name}, bytes): {e}")))
}

unsafe fn make_unknown_variant(obj: &IWbemClassObject) -> Result<VARIANT, WmiError> {
    let unk: IUnknown = obj
        .cast()
        .map_err(|e| WmiError(format!("cast to IUnknown: {e}")))?;
    Ok(VARIANT::from(unk))
}

fn get_string_prop(obj: &IWbemClassObject, name: &str) -> Option<String> {
    unsafe {
        let mut v = VARIANT::default();
        obj.Get(PCWSTR(HSTRING::from(name).as_ptr()), 0, &mut v, None, None)
            .ok()?;
        BSTR::try_from(&v).ok().map(|b| b.to_string())
    }
}

fn get_u32_prop(obj: &IWbemClassObject, name: &str) -> Option<u32> {
    unsafe {
        let mut v = VARIANT::default();
        obj.Get(PCWSTR(HSTRING::from(name).as_ptr()), 0, &mut v, None, None)
            .ok()?;
        u32::try_from(&v)
            .ok()
            .or_else(|| i32::try_from(&v).ok().map(|x| x as u32))
    }
}

fn get_bytes_prop(obj: &IWbemClassObject, name: &str) -> Option<Vec<u8>> {
    unsafe {
        let mut v = VARIANT::default();
        obj.Get(PCWSTR(HSTRING::from(name).as_ptr()), 0, &mut v, None, None)
            .ok()?;
        let raw = &*(v.as_raw() as *const _ as *const RawVariantLayout);
        if raw.vt != (VT_ARRAY | VT_UI1).0 || raw.data_ptr.is_null() {
            return None;
        }
        let sa = raw
            .data_ptr
            .cast::<windows::Win32::System::Com::SAFEARRAY>();
        let lb = SafeArrayGetLBound(sa, 1).ok()?;
        let ub = SafeArrayGetUBound(sa, 1).ok()?;
        let mut bytes = Vec::with_capacity((ub - lb + 1).max(0) as usize);
        for idx in lb..=ub {
            let mut b = 0u8;
            if SafeArrayGetElement(sa, &idx, (&mut b as *mut u8).cast::<c_void>()).is_ok() {
                bytes.push(b);
            }
        }
        Some(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_fan_level_blocks_1_to_17_and_hw_overflow() {
        assert!(validate_fan_level("fan1", 0, 58, HW_MAX_FAN1_LEVEL).is_ok());
        for lvl in 1u8..=17u8 {
            assert!(
                validate_fan_level("fan1", lvl, 58, HW_MAX_FAN1_LEVEL).is_err(),
                "level {lvl} must be rejected"
            );
        }
        assert!(validate_fan_level("fan1", 18, 58, HW_MAX_FAN1_LEVEL).is_ok());
        assert!(validate_fan_level("fan1", 58, 58, HW_MAX_FAN1_LEVEL).is_ok());
        assert!(validate_fan_level("fan1", 59, 58, HW_MAX_FAN1_LEVEL).is_err());
        // Even if caller passes a higher configured_max (e.g. 99), absolute HW limit MUST block!
        assert!(validate_fan_level("fan1", 59, 99, HW_MAX_FAN1_LEVEL).is_err());
        assert!(validate_fan_level("fan2", 61, 61, HW_MAX_FAN2_LEVEL).is_ok());
        assert!(validate_fan_level("fan2", 62, 61, HW_MAX_FAN2_LEVEL).is_err());
        assert!(validate_fan_level("fan2", 62, 99, HW_MAX_FAN2_LEVEL).is_err());
    }

    #[test]
    fn thermal_mode_v1_uses_only_v1_bytes() {
        assert_eq!(
            ThermalModeV1::from_name("default").unwrap().as_v1_byte(),
            0x30
        );
        assert_eq!(
            ThermalModeV1::from_name("balanced").unwrap().as_v1_byte(),
            0x30
        );
        assert_eq!(
            ThermalModeV1::from_name("performance")
                .unwrap()
                .as_v1_byte(),
            0x31
        );
        assert_eq!(ThermalModeV1::from_name("cool").unwrap().as_v1_byte(), 0x50);
        assert!(ThermalModeV1::from_name("0x01").is_err());
        assert!(ThermalModeV1::from_name("victus_s").is_err());
    }

    #[test]
    fn undervolt_payload_matches_ogh_exact_bytes() {
        let p = build_undervolt_payload(-165).expect("-165 mV must be accepted");
        assert_eq!(&p[0..8], &[0x00, 0x03, 0x00, 0x00, 0xA5, 0x00, 0x00, 0x00]);
        assert!(p[8..].iter().all(|&b| b == 0));

        let z = build_undervolt_payload(0).expect("0 mV reset must be accepted");
        assert_eq!(&z[0..5], &[0x00, 0x03, 0x01, 0x00, 0x00]);

        assert!(build_undervolt_payload(10).is_err());
        assert!(build_undervolt_payload(-251).is_err());
        assert!(build_undervolt_payload(-250).is_ok());
    }
}
