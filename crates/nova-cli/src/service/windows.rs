use clap::Parser;
use std::{ffi::OsString, process::ExitCode, sync::OnceLock, time::Duration};
use windows_service::{
    define_windows_service,
    service::{ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType},
    service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle},
    service_dispatcher,
};

const NAME: &str = "TensorworksNova";
static STATUS: OnceLock<ServiceStatusHandle> = OnceLock::new();
define_windows_service!(entry, service_main);

pub fn dispatch() -> ExitCode {
    match service_dispatcher::start(NAME, entry) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Service dispatcher: {e}");
            ExitCode::FAILURE
        }
    }
}

fn report(state: ServiceState, code: u32) -> Result<(), String> {
    let Some(handle) = STATUS.get() else { return Ok(()) };
    let pending = matches!(state, ServiceState::StartPending | ServiceState::StopPending);
    handle
        .set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: if state == ServiceState::Running {
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
            } else {
                ServiceControlAccept::empty()
            },
            exit_code: ServiceExitCode::Win32(code),
            checkpoint: u32::from(pending),
            wait_hint: if pending { Duration::from_secs(120) } else { Duration::ZERO },
            process_id: None,
        })
        .map_err(|e| e.to_string())
}

pub fn ready() -> Result<(), String> {
    report(ServiceState::Running, 0)
}
pub fn stopping() {
    let _ = report(ServiceState::StopPending, 0);
}

fn service_main(_: Vec<OsString>) {
    let token = crate::daemon::STOP.get_or_init(Default::default).clone();
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            token.cancel();
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let Ok(handle) = service_control_handler::register(NAME, handler) else { return };
    let _ = STATUS.set(handle);
    let _ = report(ServiceState::StartPending, 0);
    // SCM callback stacks are small in debug builds.
    let result = std::thread::Builder::new().stack_size(8 * 1024 * 1024).spawn(|| crate::run(crate::Args::parse()));
    let success = matches!(result.map(|t| t.join()), Ok(Ok(Ok(_))));
    let _ = report(ServiceState::Stopped, if success { 0 } else { 1066 });
}
