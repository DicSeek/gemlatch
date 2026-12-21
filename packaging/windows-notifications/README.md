# Windows notification watching

GemLatch watches the original Gemini tab and the Windows notification center from the same CLI. Run the watcher on the Windows user session that receives the browser notifications.

An ordinary GemLatch executable can read the original tab. For Windows notifications, install the signed notification watcher MSIX alongside the existing gateway. It supplies the Windows app identity and registers the `gemlatch-notify.exe` alias. In an interactive PowerShell session, request access once and respond to the Windows prompt.

```powershell
gemlatch-notify.exe task notification-access
gemlatch-notify.exe task watch TASK_ID --live-tab --browser-notifications
```

The JSON stream reports `notifications.web`, `notifications.windows.status`, and `notifications.matched_sources`. The Windows notification must come from a supported browser, arrive after the task starts, and carry its exact task result marker. `notifications.windows.origin` is `site_attribution` when Windows provides the Gemini site. If Windows omits the site, the exact `Gemini` title and task marker can still link the notification, reported as `title_and_task_marker`. The watcher returns the matched preview as supplied by Windows. Use the task's formal receipt for the result. The watcher reports `package_required`, `permission_required`, or `permission_denied` when desktop access is missing and keeps observing the web tab. Permission can be revoked in Windows Settings under **Privacy & security → Notifications**.

Notification matches are advisory. Task state and formal receipts still come from the gateway. The watcher does not send messages, acknowledge Windows notifications, or request permission in the background.

## Package a Windows build

Run the packaging script on Windows with PowerShell 7, the Windows SDK and a trusted code-signing certificate. Use the certificate's subject as `-Publisher` and supply a new four-part MSIX version as `-Version`. Use the architecture of the input GemLatch executable.

```powershell
./packaging/windows-notifications/pack.ps1 -Binary ./gemlatch.exe -Output ./GemLatch.NotificationWatch.msix `
  -Publisher 'CN=Your signing publisher' -Version 1.0.0.0 -CertificateThumbprint YOUR_CERTIFICATE_THUMBPRINT
Add-AppxPackage -Path ./GemLatch.NotificationWatch.msix
```

Omit `-CertificateThumbprint` to validate and create an unsigned package for packaging checks.
