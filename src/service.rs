use crate::bios_guard::{log_windows_event, EventLevel};
use crate::daemon::{self, DaemonControl, DaemonOptions};
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tracing_subscriber::fmt::MakeWriter;
use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
    SERVICE_ACCEPT_POWEREVENT, SERVICE_ACCEPT_PRESHUTDOWN, SERVICE_ACCEPT_SHUTDOWN,
    SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_POWEREVENT,
    SERVICE_CONTROL_PRESHUTDOWN, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE,
    SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW,
    SERVICE_WIN32_OWN_PROCESS,
};
use windows::Win32::UI::WindowsAndMessaging::{PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND};

pub const SERVICE_NAME: &str = "victus-ctl";
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
const EVENT_ID_SERVICE_STOPPED: u32 = 1003;
const EVENT_ID_SERVICE_ERROR: u32 = 2003;

static SERVICE_OPTS: OnceLock<ServiceOptions> = OnceLock::new();

#[derive(Debug, Clone)]
pub struct ServiceOptions {
    pub config_path: PathBuf,
    pub state_path: PathBuf,
    pub log_path: PathBuf,
}

struct ServiceCtrlContext {
    status_handle: SERVICE_STATUS_HANDLE,
    running: Arc<AtomicBool>,
    external_resume: Arc<AtomicBool>,
}

struct SharedLogWriter(Arc<Mutex<File>>);

impl Write for SharedLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Ok(mut f) = self.0.lock() {
            f.write(buf)
        } else {
            Ok(buf.len())
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Ok(mut f) = self.0.lock() {
            f.flush()
        } else {
            Ok(())
        }
    }
}

struct FileMakeWriter(Arc<Mutex<File>>);

impl<'a> MakeWriter<'a> for FileMakeWriter {
    type Writer = SharedLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        SharedLogWriter(self.0.clone())
    }
}

fn init_service_logging(log_path: &Path) {
    if let Some(parent) = log_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    if let Ok(meta) = fs::metadata(log_path) {
        if meta.len() > MAX_LOG_BYTES {
            let prev = log_path.with_extension("log.prev");
            let _ = fs::remove_file(&prev);
            let _ = fs::rename(log_path, &prev);
        }
    }
    if let Ok(file) = OpenOptions::new().create(true).append(true).open(log_path) {
        let shared = Arc::new(Mutex::new(file));
        let _ = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(FileMakeWriter(shared))
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
            )
            .try_init();
    }
}

pub fn run_windows_service(opts: ServiceOptions) -> Result<(), Box<dyn std::error::Error>> {
    init_service_logging(&opts.log_path);
    let _ = SERVICE_OPTS.set(opts);

    let mut name_utf16: Vec<u16> = SERVICE_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name_utf16.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR::null(),
            lpServiceProc: None,
        },
    ];

    let res = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    if let Err(e) = res {
        if e.code().0 as u32 == 0x8007_0427 || e.code().0 == 1063 {
            return Err(
                "Bu alt komut Windows Service Control Manager (SCM) tarafından başlatılmak içindir. Terminalden test için `victus-ctl run` kullanın."
                    .into(),
            );
        }
        return Err(format!("StartServiceCtrlDispatcherW başarısız: {e}").into());
    }
    Ok(())
}

fn report_status(
    handle: SERVICE_STATUS_HANDLE,
    state: SERVICE_STATUS_CURRENT_STATE,
    accepted: u32,
    exit_code: u32,
    wait_hint_ms: u32,
    check_point: u32,
) {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accepted,
        dwWin32ExitCode: exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: check_point,
        dwWaitHint: wait_hint_ms,
    };
    unsafe {
        let _ = SetServiceStatus(handle, &status);
    }
}

unsafe extern "system" fn service_ctrl_handler(
    control: u32,
    event_type: u32,
    _event_data: *mut c_void,
    context: *mut c_void,
) -> u32 {
    if context.is_null() {
        return ERROR_CALL_NOT_IMPLEMENTED;
    }
    let ctx = &*(context as *const ServiceCtrlContext);

    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN | SERVICE_CONTROL_PRESHUTDOWN => {
            report_status(
                ctx.status_handle,
                SERVICE_STOP_PENDING,
                0,
                0,
                10_000,
                1,
            );
            ctx.running.store(false, Ordering::SeqCst);
            0
        }
        SERVICE_CONTROL_POWEREVENT => {
            if event_type == PBT_APMRESUMEAUTOMATIC || event_type == PBT_APMRESUMESUSPEND {
                ctx.external_resume.store(true, Ordering::SeqCst);
            }
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let opts = match SERVICE_OPTS.get() {
        Some(o) => o.clone(),
        None => return,
    };

    let running = Arc::new(AtomicBool::new(true));
    let external_resume = Arc::new(AtomicBool::new(false));
    let mut ctx = Box::new(ServiceCtrlContext {
        status_handle: SERVICE_STATUS_HANDLE(std::ptr::null_mut()),
        running: running.clone(),
        external_resume: external_resume.clone(),
    });

    let ctx_ptr = (&mut *ctx as *mut ServiceCtrlContext).cast::<c_void>() as *const c_void;
    let name_h = HSTRING::from(SERVICE_NAME);
    let handle = match RegisterServiceCtrlHandlerExW(
        PCWSTR(name_h.as_ptr()),
        Some(service_ctrl_handler),
        Some(ctx_ptr),
    ) {
        Ok(h) => h,
        Err(e) => {
            tracing::error!("RegisterServiceCtrlHandlerExW başarısız: {e}");
            return;
        }
    };
    ctx.status_handle = handle;

    report_status(handle, SERVICE_START_PENDING, 0, 0, 35_000, 1);

    let accepted = SERVICE_ACCEPT_STOP
        | SERVICE_ACCEPT_SHUTDOWN
        | SERVICE_ACCEPT_PRESHUTDOWN
        | SERVICE_ACCEPT_POWEREVENT;
    let handle_raw = handle.0 as usize;

    let ctrl = DaemonControl {
        running,
        external_resume,
        register_ctrlc: false,
        startup_retry_secs: 30,
        on_ready: Some(Box::new(move || {
            let h = SERVICE_STATUS_HANDLE(handle_raw as *mut c_void);
            report_status(h, SERVICE_RUNNING, accepted, 0, 0, 0);
            tracing::info!("Windows Hizmeti ({SERVICE_NAME}) SERVICE_RUNNING durumuna geçti");
        })),
    };

    let daemon_opts = DaemonOptions {
        config_path: opts.config_path,
        state_path: opts.state_path,
        duration_secs: 0,
        status_interval_s: 30,
    };

    let exit_code = match daemon::run_daemon_with_control(daemon_opts, ctrl) {
        Ok(()) => {
            log_windows_event(
                EventLevel::Info,
                EVENT_ID_SERVICE_STOPPED,
                "victus-ctl Windows hizmeti temiz şekilde durduruldu",
            );
            0
        }
        Err(e) => {
            let msg = format!("victus-ctl Windows hizmeti hatayla sonlandı: {e}");
            tracing::error!("{msg}");
            log_windows_event(EventLevel::Error, EVENT_ID_SERVICE_ERROR, &msg);
            1
        }
    };

    report_status(handle, SERVICE_STOPPED, 0, exit_code, 0, 0);
    // `ctx` drops here AFTER SERVICE_STOPPED is reported to SCM.
}
