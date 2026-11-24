//! The Windows service: install and remove through the service control manager,
//! and the wrapper the manager starts (`aurora service run`) that turns a
//! service stop into the server's normal graceful shutdown.
//!
//! Besides the runner's containment module, the only place with `unsafe`:
//! every block is one FFI call with arguments built on the line above it.

use std::ffi::c_void;
use std::path::PathBuf;
use std::process::ExitCode;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::sync::Notify;
use windows_sys::Win32::Foundation::{
    ERROR_CALL_NOT_IMPLEMENTED, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS,
    ERROR_SERVICE_NOT_ACTIVE, ERROR_SERVICE_SPECIFIC_ERROR, NO_ERROR,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
    OpenSCManagerW, OpenServiceW, QueryServiceStatus, RegisterServiceCtrlHandlerExW, SC_ACTION,
    SC_ACTION_NONE, SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_ALL_ACCESS, SERVICE_ACCEPT_SHUTDOWN,
    SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
    SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONS_FLAG,
    SERVICE_FAILURE_ACTIONSW, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
    SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW,
    SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
};

use super::{
    Plan, RESTART_DELAY_SECS, RESTART_LIMIT, RESTART_WINDOW_SECS, RunConfig, STOP_TIMEOUT_SECS,
    windows_command_line,
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn last_error() -> (u32, std::io::Error) {
    let err = std::io::Error::last_os_error();
    (err.raw_os_error().unwrap_or(0) as u32, err)
}

/// Closes the handle when it goes out of scope.
struct ScHandle(SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenSCManagerW/OpenServiceW/CreateServiceW and is closed once.
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn open_manager() -> Result<ScHandle> {
    // SAFETY: null machine and database names mean "this computer, active database".
    let handle = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_ALL_ACCESS) };
    if handle.is_null() {
        let (_, err) = last_error();
        return Err(err)
            .context("opening the service manager (run this from an administrator prompt)");
    }
    Ok(ScHandle(handle))
}

fn configure_restarts(service: &ScHandle) -> Result<()> {
    // The last action repeats for every later failure: after RESTART_LIMIT
    // restarts inside the reset period the manager does nothing more.
    let delay_ms = RESTART_DELAY_SECS * 1000;
    let mut actions: Vec<SC_ACTION> = (0..RESTART_LIMIT)
        .map(|_| SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: delay_ms,
        })
        .collect();
    actions.push(SC_ACTION {
        Type: SC_ACTION_NONE,
        Delay: 0,
    });
    let failure = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: RESTART_WINDOW_SECS,
        lpRebootMsg: null_mut(),
        lpCommand: null_mut(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    // SAFETY: `failure` and the action array it points to outlive the call.
    let ok = unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            (&raw const failure).cast(),
        )
    };
    if ok == 0 {
        let (_, err) = last_error();
        return Err(err).context("setting the restart policy");
    }
    // Without this a non-zero exit code is not a failure, only a crash is.
    let flag = SERVICE_FAILURE_ACTIONS_FLAG {
        fFailureActionsOnNonCrashFailures: 1,
    };
    // SAFETY: `flag` outlives the call.
    let ok = unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
            (&raw const flag).cast(),
        )
    };
    if ok == 0 {
        let (_, err) = last_error();
        return Err(err).context("restarting after an error exit");
    }
    Ok(())
}

fn set_description(service: &ScHandle, text: &str) {
    let mut text = wide(text);
    let description = SERVICE_DESCRIPTIONW {
        lpDescription: text.as_mut_ptr(),
    };
    // SAFETY: `description` and `text` outlive the call. A missing description is cosmetic.
    unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_DESCRIPTION,
            (&raw const description).cast(),
        )
    };
}

pub fn log_path(config: &crate::config::Config) -> PathBuf {
    config.db_path.with_file_name("aurora-service.log")
}

pub fn install(plan: &Plan<'_>) -> Result<String> {
    if plan.install.user.is_some() {
        bail!("--user is for systemd; a Windows service runs as the Local System account");
    }
    let name = &plan.install.name;
    let command = windows_command_line(&plan.exe, name, &plan.args);
    let manager = open_manager()?;
    let (wname, wdisplay, wcommand) = (
        wide(name),
        wide(&format!("Aurora ({name})")),
        wide(&command),
    );
    // SAFETY: every pointer is a NUL-terminated buffer that lives through the call;
    // null means no load-order group, dependencies or account (Local System).
    let handle = unsafe {
        CreateServiceW(
            manager.0,
            wname.as_ptr(),
            wdisplay.as_ptr(),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            wcommand.as_ptr(),
            null(),
            null_mut(),
            null(),
            null(),
            null(),
        )
    };
    if handle.is_null() {
        let (code, err) = last_error();
        if code == ERROR_SERVICE_EXISTS {
            bail!(
                "a service named {name} already exists; run `aurora service uninstall --name {name}` first"
            );
        }
        return Err(err).context("creating the service");
    }
    let service = ScHandle(handle);
    let finish = || -> Result<()> {
        configure_restarts(&service)?;
        set_description(&service, "Aurora issue tracker and agent runner");
        if plan.install.now {
            // SAFETY: no arguments are passed.
            if unsafe { StartServiceW(service.0, 0, null()) } == 0 {
                let (_, err) = last_error();
                return Err(err).context("starting the service");
            }
        }
        Ok(())
    };
    if let Err(err) = finish() {
        // A service without its restart policy would silently not restart.
        // SAFETY: the handle is valid and owned here.
        unsafe { DeleteService(service.0) };
        return Err(err.context("the service was not installed"));
    }
    Ok(format!(
        "installed service {name}; it starts at boot{} and restarts {RESTART_LIMIT} times at most \
         in {} minutes after a failure. Why it stopped: {}",
        if plan.install.now {
            " and is starting now"
        } else {
            ""
        },
        RESTART_WINDOW_SECS / 60,
        log_path(&plan.install.config).display(),
    ))
}

pub fn uninstall(name: &str) -> Result<String> {
    let manager = open_manager()?;
    let wname = wide(name);
    // SAFETY: `wname` is NUL-terminated and outlives the call.
    let handle = unsafe { OpenServiceW(manager.0, wname.as_ptr(), SERVICE_ALL_ACCESS) };
    if handle.is_null() {
        let (code, err) = last_error();
        if code == ERROR_SERVICE_DOES_NOT_EXIST {
            bail!("no service named {name}: nothing to remove");
        }
        return Err(err).context("opening the service");
    }
    let service = ScHandle(handle);
    let mut status = SERVICE_STATUS {
        dwServiceType: 0,
        dwCurrentState: 0,
        dwControlsAccepted: 0,
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 0,
    };
    // SAFETY: `status` is a valid out-parameter for both calls.
    if unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) } == 0 {
        let (code, err) = last_error();
        if code != ERROR_SERVICE_NOT_ACTIVE {
            return Err(err).context("stopping the service");
        }
    } else {
        let deadline = Instant::now() + Duration::from_secs(u64::from(STOP_TIMEOUT_SECS) + 10);
        // SAFETY: as above.
        while unsafe { QueryServiceStatus(service.0, &mut status) } != 0
            && status.dwCurrentState != SERVICE_STOPPED
        {
            if Instant::now() > deadline {
                bail!("the service did not stop in time; it was not removed");
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    // SAFETY: the handle is valid; deletion completes when the last handle closes.
    if unsafe { DeleteService(service.0) } == 0 {
        let (_, err) = last_error();
        return Err(err).context("removing the service");
    }
    Ok(format!("removed service {name}"))
}

// ---- the wrapper the service manager starts --------------------------------

static CONFIG: Mutex<Option<RunConfig>> = Mutex::new(None);
static STATUS_HANDLE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static STOP: Notify = Notify::const_new();
/// The control code that asked for the stop; 0 while none has.
static STOP_CODE: AtomicU32 = AtomicU32::new(0);
static FAILED: AtomicBool = AtomicBool::new(false);

fn report(state: u32, accepted: u32, exit: Option<bool>, wait_hint_ms: u32) {
    let handle: SERVICE_STATUS_HANDLE = STATUS_HANDLE.load(Ordering::SeqCst);
    if handle.is_null() {
        return;
    }
    let failed = exit == Some(false);
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accepted,
        dwWin32ExitCode: if failed {
            ERROR_SERVICE_SPECIFIC_ERROR
        } else {
            NO_ERROR
        },
        dwServiceSpecificExitCode: u32::from(failed),
        dwCheckPoint: 0,
        dwWaitHint: wait_hint_ms,
    };
    // SAFETY: the handle came from RegisterServiceCtrlHandlerExW; `status` outlives the call.
    unsafe { SetServiceStatus(handle, &status) };
}

fn stop_reason(code: u32) -> &'static str {
    match code {
        SERVICE_CONTROL_SHUTDOWN => "the computer is shutting down",
        SERVICE_CONTROL_STOP => "the service was stopped (service manager or `sc stop`)",
        _ => "no stop was requested",
    }
}

unsafe extern "system" fn control_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            STOP_CODE.store(control, Ordering::SeqCst);
            report(SERVICE_STOP_PENDING, 0, None, STOP_TIMEOUT_SECS * 1000);
            tracing::info!(reason = stop_reason(control), "stop requested");
            STOP.notify_one();
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
    // A panic must not unwind into the service manager.
    let outcome = std::panic::catch_unwind(service_body);
    if outcome.is_err() {
        tracing::error!("the service wrapper panicked");
        FAILED.store(true, Ordering::SeqCst);
        report(SERVICE_STOPPED, 0, Some(false), 0);
    }
}

fn service_body() {
    let Some(run) = CONFIG.lock().ok().and_then(|mut slot| slot.take()) else {
        tracing::error!("no configuration for the service");
        FAILED.store(true, Ordering::SeqCst);
        return;
    };
    let wname = wide(&run.name);
    // SAFETY: `wname` is NUL-terminated; the handler is a plain function and takes no context.
    let handle =
        unsafe { RegisterServiceCtrlHandlerExW(wname.as_ptr(), Some(control_handler), null()) };
    if handle.is_null() {
        let (_, err) = last_error();
        tracing::error!(%err, "cannot register with the service manager");
        FAILED.store(true, Ordering::SeqCst);
        return;
    }
    STATUS_HANDLE.store(handle, Ordering::SeqCst);
    report(SERVICE_START_PENDING, 0, None, 30_000);

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!(%err, "cannot start the async runtime");
            FAILED.store(true, Ordering::SeqCst);
            report(SERVICE_STOPPED, 0, Some(false), 0);
            return;
        }
    };
    let signal = async {
        STOP.notified().await;
        stop_reason(STOP_CODE.load(Ordering::SeqCst))
    };
    // The server starts listening inside `launch::run`; a start-up failure
    // ends it at once and is reported below as a failed stop.
    report(
        SERVICE_RUNNING,
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
        None,
        0,
    );
    let result = runtime.block_on(crate::launch::run(*run.config, signal));
    let requested = STOP_CODE.load(Ordering::SeqCst) != 0;
    let clean = match &result {
        Ok(()) if requested => {
            tracing::info!(
                reason = stop_reason(STOP_CODE.load(Ordering::SeqCst)),
                "service stopped"
            );
            true
        }
        Ok(()) => {
            tracing::error!(
                "the server returned without a stop request; reporting a failure so it is restarted"
            );
            false
        }
        Err(err) => {
            tracing::error!(error = %format!("{err:#}"), "the server stopped with an error");
            false
        }
    };
    FAILED.store(!clean, Ordering::SeqCst);
    report(SERVICE_STOPPED, 0, Some(clean), 0);
}

fn init_logging(config: &crate::config::Config) -> Result<PathBuf> {
    let path = log_path(config);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("opening the log file {}", path.display()))?;
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_ansi(false)
        .with_writer(Mutex::new(file))
        .try_init()
        .map_err(|err| anyhow::anyhow!("installing the logger: {err}"))?;
    // A crash that is not a request panic ends the process: leave its cause in the log.
    std::panic::set_hook(Box::new(|info| {
        tracing::error!(panic = %info, "panic");
    }));
    Ok(path)
}

pub fn run(run: RunConfig) -> ExitCode {
    let log = match init_logging(&run.config) {
        Ok(path) => path,
        Err(err) => {
            eprintln!("aurora: {err:#}");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        pid = std::process::id(),
        service = %run.name,
        log = %log.display(),
        "service starting"
    );
    let name = wide(&run.name);
    match CONFIG.lock() {
        Ok(mut slot) => *slot = Some(run),
        Err(_) => return ExitCode::FAILURE,
    }
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_ptr().cast_mut(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: null_mut(),
            lpServiceProc: None,
        },
    ];
    // SAFETY: the table is terminated by a null entry and outlives the call,
    // which returns only after the service has stopped.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        let (_, err) = last_error();
        tracing::error!(%err, "not started by the service manager");
        eprintln!(
            "aurora: `service run` is started by the Windows service manager, not by hand ({err})"
        );
        return ExitCode::FAILURE;
    }
    if FAILED.load(Ordering::SeqCst) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
