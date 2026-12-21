use std::time::{Duration, Instant};

use jiff::Timestamp;
use windows::UI::Notifications::Management::{
    UserNotificationListener, UserNotificationListenerAccessStatus as Access,
};
use windows::UI::Notifications::{KnownNotificationBindings, NotificationKinds, UserNotification};
use windows::Win32::Foundation::{APPMODEL_ERROR_NO_PACKAGE, ERROR_INSUFFICIENT_BUFFER};
use windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;
use windows::Win32::System::WinRT::{
    RO_INIT_MULTITHREADED, RO_INIT_SINGLETHREADED, RO_INIT_TYPE, RoInitialize, RoUninitialize,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
    PeekMessageW, QS_ALLINPUT, TranslateMessage,
};
use windows::core::{HSTRING, Result};
use windows_future::{AsyncStatus, IAsyncOperation};

use super::{DesktopNotification, from_gemini, matches_task, notification_origin};
use crate::redact::{Redactor, TextKind};

const READ_TIMEOUT: Duration = Duration::from_secs(2);
const PERMISSION_TIMEOUT: Duration = Duration::from_secs(120);
const WINDOWS_TO_UNIX_MS: i64 = 11_644_473_600_000;
const BROWSERS: &[&str] = &[
    "ego (lite)",
    "Google Chrome",
    "Microsoft Edge",
    "CloakBrowser",
];

struct Apartment;

impl Apartment {
    fn initialize(kind: RO_INIT_TYPE) -> Result<Self> {
        // The guard stays on the calling thread for the life of its WinRT objects.
        unsafe { RoInitialize(kind)? };
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

fn package_identity() -> Result<bool> {
    let mut len = 0;
    // A null buffer asks Windows for the size of the calling app's package name.
    match unsafe { GetCurrentPackageFullName(&mut len, None) } {
        ERROR_INSUFFICIENT_BUFFER => Ok(true),
        APPMODEL_ERROR_NO_PACKAGE => Ok(false),
        status => {
            status.ok()?;
            Ok(len != 0)
        }
    }
}

fn wait_for_operation<T: windows::core::RuntimeType>(
    operation: IAsyncOperation<T>,
    timeout: Duration,
    wait: impl Fn(),
) -> Result<Option<T>> {
    let deadline = Instant::now() + timeout;
    while operation.Status()? == AsyncStatus::Started {
        if Instant::now() >= deadline {
            let _ = operation.Cancel();
            return Ok(None);
        }
        wait();
    }
    operation.GetResults().map(Some)
}

pub(super) fn read(marker: Option<&str>, created_at: Option<Timestamp>) -> DesktopNotification {
    snapshot(marker, created_at).unwrap_or(DesktopNotification::Unavailable)
}

fn snapshot(marker: Option<&str>, created_at: Option<Timestamp>) -> Result<DesktopNotification> {
    if !package_identity()? {
        return Ok(DesktopNotification::PackageRequired);
    }
    let _apartment = Apartment::initialize(RO_INIT_MULTITHREADED)?;
    let listener = UserNotificationListener::Current()?;
    match listener.GetAccessStatus()? {
        Access::Allowed => {}
        Access::Denied => return Ok(DesktopNotification::PermissionDenied),
        _ => return Ok(DesktopNotification::PermissionRequired),
    }
    let Some(notices) = wait_for_operation(
        listener.GetNotificationsAsync(NotificationKinds::Toast)?,
        READ_TIMEOUT,
        || std::thread::sleep(Duration::from_millis(25)),
    )?
    else {
        return Ok(DesktopNotification::Unavailable);
    };

    let mut newest = None;
    let mut unlinked = false;
    for notice in notices {
        match read_gemini_notice(&notice, marker, created_at) {
            Ok(Some(DesktopNotification::Unlinked)) => unlinked = true,
            Ok(Some(
                candidate @ DesktopNotification::Matched {
                    received_at, id, ..
                },
            )) => {
                let key = (received_at, id);
                if newest.as_ref().is_none_or(|(previous, _)| key > *previous) {
                    newest = Some((key, candidate));
                }
            }
            _ => {}
        }
    }
    Ok(newest.map_or_else(
        || {
            if unlinked {
                DesktopNotification::Unlinked
            } else {
                DesktopNotification::None
            }
        },
        |(_, candidate)| candidate,
    ))
}

fn read_gemini_notice(
    notice: &UserNotification,
    marker: Option<&str>,
    created_at: Option<Timestamp>,
) -> Result<Option<DesktopNotification>> {
    let application = notice.AppInfo()?.DisplayInfo()?.DisplayName()?.to_string();
    if !BROWSERS
        .iter()
        .any(|name| name.eq_ignore_ascii_case(&application))
    {
        return Ok(None);
    }
    let text = notice
        .Notification()?
        .Visual()?
        .GetBinding(&KnownNotificationBindings::ToastGeneric()?)?
        .GetTextElements()?;
    let mut gemini_attribution = None;
    let mut lines = Vec::new();
    for element in text {
        let value = element.Text()?.to_string();
        let is_attribution = element
            .Hints()
            .and_then(|hints| hints.Lookup(&HSTRING::from("placement")))
            .is_ok_and(|value| value == "attribution");
        if is_attribution {
            gemini_attribution = Some(gemini_attribution.unwrap_or(true) && from_gemini(&value));
        } else if !value.is_empty() {
            lines.push(value);
        }
    }
    let mut lines = lines.into_iter();
    let title = lines.next().unwrap_or_default();
    let body = lines.collect::<Vec<_>>().join("\n");
    let Ok(received_at) = Timestamp::from_millisecond(
        notice.CreationTime()?.UniversalTime / 10_000 - WINDOWS_TO_UNIX_MS,
    ) else {
        return Ok(None);
    };
    let task_matches = created_at.is_some_and(|created_at| received_at >= created_at)
        && matches_task(&body, marker);
    let Some(origin) = notification_origin(gemini_attribution, &title, task_matches) else {
        return Ok(None);
    };
    if !task_matches {
        return Ok(Some(DesktopNotification::Unlinked));
    }
    let redact = Redactor::default();
    Ok(Some(DesktopNotification::Matched {
        id: notice.Id()?,
        application,
        received_at,
        title: redact.redact(TextKind::Output, &title),
        body: redact.redact(TextKind::Output, &body),
        origin,
    }))
}

pub(super) fn request_access() -> i32 {
    match ask_for_access() {
        Ok(Some(Access::Allowed)) => {
            println!("Windows notification access is enabled.");
            0
        }
        Ok(Some(Access::Denied)) => {
            eprintln!(
                "Windows denied notification access. Check Settings > Privacy & security > Notifications."
            );
            1
        }
        Ok(_) => {
            eprintln!(
                "Windows notification access remains unset. Use the packaged GemLatch CLI to request access."
            );
            1
        }
        Err(error) => {
            eprintln!("gemlatch task notification-access: {error}");
            1
        }
    }
}

fn ask_for_access() -> Result<Option<Access>> {
    if !package_identity()? {
        return Ok(None);
    }
    let _apartment = Apartment::initialize(RO_INIT_SINGLETHREADED)?;
    let listener = UserNotificationListener::Current()?;
    println!(
        "Windows will ask for access to this user's notifications. GemLatch only uses matched Gemini task notices."
    );
    wait_for_operation(
        listener.RequestAccessAsync()?,
        PERMISSION_TIMEOUT,
        || unsafe {
            // Windows delivers the consent result on this STA thread.
            MsgWaitForMultipleObjectsEx(None, 40, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        },
    )
}
