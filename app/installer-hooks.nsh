; newrecord's NSIS hooks (Tauri bundler). Uninstalling also removes the Start with Windows entry
; the app adds (HKCU Run). Recordings and settings stay where they are.
!macro NSIS_HOOK_PREUNINSTALL
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "newrecord"
!macroend
