; Source-only registration. Runtime never writes registry or shortcuts.
!define MEETILY_TOAST_APP "com.meetily.ai"
!define MEETILY_TOAST_CLSID "{710D84A8-3814-4D69-9EB0-3C349D931A14}"
!define MEETILY_TOAST_KEY "Software\Classes\AppUserModelId\${MEETILY_TOAST_APP}"
!define MEETILY_TOAST_COM "Software\Classes\CLSID\${MEETILY_TOAST_CLSID}"
!define MEETILY_LEGACY_UNINSTALL "Software\Microsoft\Windows\CurrentVersion\Uninstall\meetily"

!macro MEETILY_RENAME_LEGACY_SHORTCUT FOLDER
  !insertmacro IsShortcutTarget "${FOLDER}\meetily.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
  Pop $0
  ${If} $0 = 1
  ${AndIfNot} ${FileExists} "${FOLDER}\${PRODUCTNAME}.lnk"
    Rename "${FOLDER}\meetily.lnk" "${FOLDER}\${PRODUCTNAME}.lnk"
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREINSTALL
  ${If} $UpdateMode == 1
  ${AndIf} $INSTDIR == "$LOCALAPPDATA\${PRODUCTNAME}"
    Push $0
    Push $1
    ReadRegStr $0 HKCU "${MEETILY_LEGACY_UNINSTALL}" "UninstallString"
    ReadRegStr $1 HKCU "${MEETILY_TOAST_KEY}" "MeetilyNotificationExecutable"
    ${If} $0 == '"$LOCALAPPDATA\meetily\uninstall.exe"'
    ${AndIf} $1 == "$LOCALAPPDATA\meetily\${MAINBINARYNAME}.exe"
    ${AndIf} ${FileExists} "$LOCALAPPDATA\meetily\${MAINBINARYNAME}.exe"
      StrCpy $INSTDIR "$LOCALAPPDATA\meetily"
      SetOutPath $INSTDIR
    ${EndIf}
    Pop $1
    Pop $0
  ${EndIf}
!macroend

; RegOpenKeyEx distinguishes missing keys (2) from access/errors. A key with
; no default or known values still exists and must prove executable ownership.
!macro MEETILY_CHECK_IDENTITY PARENT CHILD KEY SUFFIX
  System::Call 'advapi32::RegOpenKeyExW(p -2147483647, w "${KEY}", i 0, i 0x20019, *p .r0) i .r1'
  StrCmp $1 2 meetily_absent_${SUFFIX}
  StrCmp $1 0 0 meetily_toast_registration_end
  System::Call 'advapi32::RegCloseKey(p r0)'
  ReadRegStr $0 HKCU "${KEY}" "MeetilyNotificationOwner"
  StrCmp $0 "Meetily.Notifications.v1" 0 meetily_toast_registration_end
  ReadRegStr $0 HKCU "${KEY}" "MeetilyNotificationExecutable"
  StrCmp $0 "$INSTDIR\${MAINBINARYNAME}.exe" 0 meetily_toast_registration_end
meetily_absent_${SUFFIX}:
!macroend

!macro NSIS_HOOK_POSTINSTALL
  Push $0
  Push $1
  !insertmacro MEETILY_CHECK_IDENTITY "Software\Classes\AppUserModelId" "${MEETILY_TOAST_APP}" "${MEETILY_TOAST_KEY}" app
  !insertmacro MEETILY_CHECK_IDENTITY "Software\Classes\CLSID" "${MEETILY_TOAST_CLSID}" "${MEETILY_TOAST_COM}" com
  WriteRegStr HKCU "${MEETILY_TOAST_KEY}" "MeetilyNotificationOwner" "Meetily.Notifications.v1"
  WriteRegStr HKCU "${MEETILY_TOAST_KEY}" "MeetilyNotificationExecutable" "$INSTDIR\${MAINBINARYNAME}.exe"
  WriteRegStr HKCU "${MEETILY_TOAST_KEY}" "MeetilyNotificationInstallation" "nsis:${VERSION}"
  WriteRegStr HKCU "${MEETILY_TOAST_KEY}" "DisplayName" "${PRODUCTNAME}"
  WriteRegStr HKCU "${MEETILY_TOAST_KEY}" "CustomActivator" "${MEETILY_TOAST_CLSID}"
  WriteRegStr HKCU "${MEETILY_TOAST_COM}" "MeetilyNotificationOwner" "Meetily.Notifications.v1"
  WriteRegStr HKCU "${MEETILY_TOAST_COM}" "MeetilyNotificationExecutable" "$INSTDIR\${MAINBINARYNAME}.exe"
  WriteRegStr HKCU "${MEETILY_TOAST_COM}" "MeetilyNotificationInstallation" "nsis:${VERSION}"
  WriteRegStr HKCU "${MEETILY_TOAST_COM}\LocalServer32" "" '$\"$INSTDIR\${MAINBINARYNAME}.exe$\" --notification-com-server'
meetily_toast_registration_end:
  ; Tauri may already have selected the old install directory before PREINSTALL.
  ; Retire its old entry only when it describes the executable just replaced.
  ${If} $UpdateMode == 1
  ${AndIf} "${PRODUCTNAME}" != "meetily"
    ReadRegStr $0 HKCU "${MEETILY_LEGACY_UNINSTALL}" "UninstallString"
    ReadRegStr $1 HKCU "${MEETILY_LEGACY_UNINSTALL}" "DisplayVersion"
    ${If} $0 == '"$INSTDIR\uninstall.exe"'
    ${AndIf} $1 == "0.5.1"
      !insertmacro MEETILY_RENAME_LEGACY_SHORTCUT "$SMPROGRAMS"
      !insertmacro MEETILY_RENAME_LEGACY_SHORTCUT "$DESKTOP"
      DeleteRegKey HKCU "${MEETILY_LEGACY_UNINSTALL}"
    ${EndIf}
  ${EndIf}
  Pop $1
  Pop $0
!macroend

!macro MEETILY_REMOVE_OWN_IDENTITY KEY SUFFIX
  ReadRegStr $0 HKCU "${KEY}" "MeetilyNotificationOwner"
  StrCmp $0 "Meetily.Notifications.v1" 0 meetily_keep_${SUFFIX}
  ReadRegStr $0 HKCU "${KEY}" "MeetilyNotificationExecutable"
  StrCmp $0 "$INSTDIR\${MAINBINARYNAME}.exe" 0 meetily_keep_${SUFFIX}
  ReadRegStr $0 HKCU "${KEY}" "MeetilyNotificationInstallation"
  StrCmp $0 "nsis:${VERSION}" 0 meetily_keep_${SUFFIX}
  DeleteRegKey HKCU "${KEY}"
meetily_keep_${SUFFIX}:
!macroend
!macro NSIS_HOOK_PREUNINSTALL
  Push $0
  !insertmacro MEETILY_REMOVE_OWN_IDENTITY "${MEETILY_TOAST_KEY}" app
  !insertmacro MEETILY_REMOVE_OWN_IDENTITY "${MEETILY_TOAST_COM}" com
  Pop $0
!macroend
