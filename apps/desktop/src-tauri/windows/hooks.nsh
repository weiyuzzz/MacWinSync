; MacWinSync NSIS installer hooks (v0.2.1).
;
; The app listens on TCP 53318 (sync) and 53319 (pairing) for inbound
; LAN connections. Without a firewall rule Windows shows the
; "Windows Defender Firewall has blocked some features" prompt on
; first inbound connection — or silently drops it. The installer adds
; one program-scoped inbound rule so the prompt never appears; the
; uninstaller removes it.
;
; The rule is program-scoped (not port-scoped): only MacWinSync.exe
; gets the exception, and only for inbound TCP. No profile is named,
; so it applies to private, domain and public networks alike — the
; ports are LAN-only sync ports, and the app still requires a paired
; certificate before it talks to anyone.
;
; netsh needs admin rights. That is why tauri.conf.json sets
; installMode "perMachine": the installer itself runs elevated, so
; these hooks can add/remove the rule. With a per-user install the
; netsh calls would fail silently and the rule would never exist.
;
; Referenced from tauri.conf.json:
;   "bundle": { "windows": { "nsis": { "installerHooks": "./windows/hooks.nsh" } } }

!macro NSIS_HOOK_POSTINSTALL
  ; Delete first so a reinstall does not stack duplicate rules.
  ExecWait 'netsh advfirewall firewall delete rule name="MacWinSync"'
  ExecWait 'netsh advfirewall firewall add rule name="MacWinSync" dir=in action=allow program="$INSTDIR\MacWinSync.exe" enable=yes'
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ExecWait 'netsh advfirewall firewall delete rule name="MacWinSync"'
!macroend
