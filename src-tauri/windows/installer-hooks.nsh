; NSIS installer hooks for Kiosk Desktop (wired in tauri.windows.conf.json →
; bundle.windows.nsis.installerHooks).
;
; Why: Kiosk starts two helper processes from its install folder, MariaDB
; (resources\mariadb\bin\mariadbd.exe) and the backend JVM
; (resources\jre\bin\java.exe). They are stopped only when Kiosk exits
; normally. Tauri's own "app is running" check force-kills kiosk-desktop.exe,
; which skips that shutdown, so the helpers kept running, kept their files
; locked, and installing a new version over the old one failed until the old
; one was uninstalled.
;
; Tauri runs NSIS_HOOK_PREINSTALL / NSIS_HOOK_PREUNINSTALL before that check,
; so here we:
;   1. ask a running Kiosk to close its window (a normal exit — it then shuts
;      MariaDB and Java down cleanly) and wait up to 45 s;
;   2. force-stop anything still running from THIS install folder only
;      (kiosk-desktop, java/javaw, mariadbd) — never processes elsewhere,
;      e.g. a separate MariaDB or Java the shop uses.
; Shop data lives in %APPDATA%\Palmart, not in the install folder, so
; replacing the install folder does not touch the database files.

!macro KIOSK_STOP_OWN_PROCESSES
  DetailPrint "Closing Kiosk and its local database before continuing..."
  nsExec::ExecToLog `"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "& { $$d = '$INSTDIR'.TrimEnd('\'); $$mine = { param($$n) Get-Process -Name $$n -ErrorAction SilentlyContinue | Where-Object { $$_.Path -and $$_.Path.StartsWith($$d + '\', [StringComparison]::OrdinalIgnoreCase) } }; $$app = & $$mine 'kiosk-desktop'; if ($$app) { $$app | ForEach-Object { [void]$$_.CloseMainWindow() }; $$until = (Get-Date).AddSeconds(45); while ((Get-Date) -lt $$until -and (& $$mine 'kiosk-desktop')) { Start-Sleep -Milliseconds 500 } }; foreach ($$n in 'kiosk-desktop','java','javaw','mariadbd') { & $$mine $$n | Stop-Process -Force -ErrorAction SilentlyContinue }; Start-Sleep -Milliseconds 800 }"`
  Pop $0
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro KIOSK_STOP_OWN_PROCESSES
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro KIOSK_STOP_OWN_PROCESSES
!macroend
