; MacWinSync NSIS installer hooks (v0.2.1, firewall scope tightened
; in Round 2, #35).
;
; The app listens on TCP 53318 (sync) and 53319 (pairing) for inbound
; LAN connections. Without a firewall rule Windows shows the
; "Windows Defender Firewall has blocked some features" prompt on
; first inbound connection — or silently drops it. The installer adds
; one inbound rule so the prompt never appears; the uninstaller
; removes it.
;
; The rule is scoped three ways (Round 2, #35):
; - program: only MacWinSync.exe gets the exception;
; - protocol + localport: TCP 53318/53319 only. The pre-#35 rule was
;   program-scoped with no port limit, so any port the binary opened
;   was allowed through;
; - remoteip: the private LAN ranges (RFC 1918: 10/8, 172.16/12,
;   192.168/16) plus 100.64/10, the CGNAT range Tailscale uses for
;   tailnet peers. Public internet addresses cannot reach the sync
;   or pairing ports through this rule at all.
;
; Deliberately NOT scoped:
; - profile: the Tailscale adapter usually lands in the Public (or
;   Unidentified) profile, so restricting the rule to private/domain
;   would silently break the optional Tailscale case the remoteip
;   range above explicitly covers. The ports are LAN-only sync ports,
;   and the app still requires a paired certificate before it talks
;   to anyone;
; - remoteip=localsubnet instead of the ranges above: cross-subnet
;   LAN sync is a supported fallback (the remembered-address dial),
;   and localsubnet would break it.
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
  ExecWait 'netsh advfirewall firewall add rule name="MacWinSync" dir=in action=allow program="$INSTDIR\MacWinSync.exe" protocol=tcp localport=53318,53319 remoteip=10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,100.64.0.0/10 enable=yes'
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ExecWait 'netsh advfirewall firewall delete rule name="MacWinSync"'
!macroend
