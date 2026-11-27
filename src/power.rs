//! Windows-only power handling
//!
//! OpenDeck does not forward system suspend or shutdown to plugins, and on Windows it
//! terminates plugin processes on exit, so the devices never receive the sleep command
//! and their LCD backlight stays on while the PC is asleep or powered off.
//!
//! To work around that, we subscribe to Windows' own notifications:
//! - `PowerRegisterSuspendResumeNotification` for system suspend (sleep / hibernate)
//! - `SetConsoleCtrlHandler` for shutdown, logoff and console close
//!
//! Both callbacks are invoked on OS threads outside of the tokio runtime and Windows waits
//! for them to return, so we block there (with a timeout) until devices are put to sleep.
//!
//! No extra crates are used: the needed WinAPI functions are declared by hand, and
//! `powrprof.dll` is loaded dynamically so linking works with both MSVC and GNU toolchains.

use std::{
    ffi::{c_char, c_void},
    ptr::null_mut,
    sync::OnceLock,
    time::Duration,
};

use tokio::runtime::Handle;

use crate::DEVICES;

static RUNTIME: OnceLock<Handle> = OnceLock::new();

/// How long we are allowed to block a system callback
const ACTION_TIMEOUT: Duration = Duration::from_secs(2);

const CTRL_CLOSE_EVENT: u32 = 2;
const CTRL_LOGOFF_EVENT: u32 = 5;
const CTRL_SHUTDOWN_EVENT: u32 = 6;

const DEVICE_NOTIFY_CALLBACK: u32 = 2;
const PBT_APMSUSPEND: u32 = 0x4;
const ERROR_SUCCESS: u32 = 0;

type PowerCallback =
    unsafe extern "system" fn(context: *const c_void, kind: u32, setting: *const c_void) -> u32;

type PowerRegisterSuspendResumeNotificationFn = unsafe extern "system" fn(
    flags: u32,
    recipient: *const c_void,
    registration: *mut *mut c_void,
) -> u32;

/// `DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS`
#[repr(C)]
struct DeviceNotifySubscribeParameters {
    callback: Option<PowerCallback>,
    context: *mut c_void,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetConsoleCtrlHandler(
        handler: Option<unsafe extern "system" fn(kind: u32) -> i32>,
        add: i32,
    ) -> i32;
    fn LoadLibraryA(name: *const c_char) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *const c_void;
}

#[derive(Clone, Copy, Debug)]
enum Action {
    /// System goes to sleep, turn the screen off
    Sleep,
    /// System shuts down, clear the screen and turn it off
    Shutdown,
}

/// Registers Windows power and shutdown notifications
pub fn init(handle: Handle) {
    if RUNTIME.set(handle).is_err() {
        return;
    }

    unsafe {
        if SetConsoleCtrlHandler(Some(ctrl_handler), 1) == 0 {
            log::error!("Failed to register console control handler");
        } else {
            log::info!("Registered console control handler");
        }

        register_suspend_notification();
    }
}

unsafe fn register_suspend_notification() {
    let module = unsafe { LoadLibraryA(c"powrprof.dll".as_ptr()) };

    if module.is_null() {
        log::error!("Failed to load powrprof.dll, suspend handling is disabled");
        return;
    }

    let proc =
        unsafe { GetProcAddress(module, c"PowerRegisterSuspendResumeNotification".as_ptr()) };

    if proc.is_null() {
        log::error!("PowerRegisterSuspendResumeNotification is not available");
        return;
    }

    let register: PowerRegisterSuspendResumeNotificationFn = unsafe { std::mem::transmute(proc) };

    // Windows keeps the pointer for the whole registration lifetime, so leak it
    let params = Box::leak(Box::new(DeviceNotifySubscribeParameters {
        callback: Some(power_callback),
        context: null_mut(),
    }));

    let mut registration: *mut c_void = null_mut();

    let status = unsafe {
        register(
            DEVICE_NOTIFY_CALLBACK,
            params as *mut DeviceNotifySubscribeParameters as *const c_void,
            &mut registration,
        )
    };

    if status == ERROR_SUCCESS {
        log::info!("Registered suspend notification");
    } else {
        log::error!("Failed to register suspend notification: {}", status);
    }
}

unsafe extern "system" fn power_callback(
    _context: *const c_void,
    kind: u32,
    _setting: *const c_void,
) -> u32 {
    // Resume is handled by OpenDeck's systemDidWakeUp event, which resets the devices
    if kind == PBT_APMSUSPEND {
        log::info!("System is suspending, putting devices to sleep");
        run_blocking(Action::Sleep);
    }

    ERROR_SUCCESS
}

unsafe extern "system" fn ctrl_handler(kind: u32) -> i32 {
    if matches!(
        kind,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    ) {
        log::info!(
            "Received console control event {}, shutting down devices",
            kind
        );
        run_blocking(Action::Shutdown);
    }

    // Let the default handler proceed (it terminates the process)
    0
}

/// Applies the action to all connected devices, blocking the current (non-runtime) thread
fn run_blocking(action: Action) {
    let Some(handle) = RUNTIME.get() else {
        return;
    };

    let result = handle.block_on(async {
        tokio::time::timeout(ACTION_TIMEOUT, async {
            let devices = DEVICES.read().await;

            for (id, device) in devices.iter() {
                let result = match action {
                    Action::Sleep => device.sleep().await,
                    Action::Shutdown => device.shutdown().await,
                };

                match result {
                    Ok(()) => log::info!("Device {} handled {:?}", id, action),
                    Err(err) => log::error!("Device {} failed to handle {:?}: {}", id, action, err),
                }
            }
        })
        .await
    });

    if result.is_err() {
        log::warn!("Timed out while handling {:?}", action);
    }
}
