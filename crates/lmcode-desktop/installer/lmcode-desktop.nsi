; LMCODE Desktop (Pure Native Rust GPU) — Windows NSIS Per-User Installer
; Builds with: makensis /DPRODUCT_VERSION=0.10.6 /DSTAGE_DIR=stage /DOUT_FILE=LMCODE-Setup-0.10.6-x64.exe lmcode-desktop.nsi

!include "MUI2.nsh"

!ifndef PRODUCT_VERSION
  !define PRODUCT_VERSION "0.10.6"
!endif

!ifndef STAGE_DIR
  !define STAGE_DIR "stage"
!endif

!ifndef OUT_FILE
  !define OUT_FILE "LMCODE-Setup-${PRODUCT_VERSION}-x64.exe"
!endif

!define PRODUCT_NAME "LMCODE"
!define PRODUCT_PUBLISHER "Lyin01 (Liumir)"
!define PRODUCT_WEB_SITE "https://github.com/Lyin01/LMcode-desktop"
!define UNINST_REG_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\LMCODE-Native"

Name "${PRODUCT_NAME} ${PRODUCT_VERSION}"
OutFile "${OUT_FILE}"
Unicode True
RequestExecutionLevel user
InstallDir "$LOCALAPPDATA\Programs\LMCODE"
InstallDirRegKey HKCU "${UNINST_REG_KEY}" "InstallLocation"
SetCompressor /SOLID lzma

VIProductVersion "${PRODUCT_VERSION}.0"
VIAddVersionKey "ProductName" "${PRODUCT_NAME}"
VIAddVersionKey "CompanyName" "${PRODUCT_PUBLISHER}"
VIAddVersionKey "LegalCopyright" "Copyright (c) 2026 ${PRODUCT_PUBLISHER}"
VIAddVersionKey "FileDescription" "LMCODE Native Rust GPU Desktop Installer"
VIAddVersionKey "FileVersion" "${PRODUCT_VERSION}"
VIAddVersionKey "ProductVersion" "${PRODUCT_VERSION}"

!define MUI_ABORTWARNING
!define MUI_ICON "..\icons\icon.ico"
!define MUI_UNICON "..\icons\icon.ico"
!define MUI_FINISHPAGE_RUN "$INSTDIR\lmcode-desktop.exe"
!define MUI_FINISHPAGE_RUN_TEXT "立即启动 LMCODE"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

Section "LMCODE Desktop" SecMain
  SectionIn RO
  SetOutPath "$INSTDIR"

  ; Close any running native or legacy Electron instance cleanly before overwriting
  nsExec::ExecToStack 'taskkill /IM lmcode-desktop.exe /F'
  nsExec::ExecToStack 'taskkill /IM LMCODE.exe /F'

  File "${STAGE_DIR}\lmcode-desktop.exe"

  ; Bundle LMD Purge presets & skills resources if staged at build time
  !if /FileExists "${STAGE_DIR}\resources"
    SetOutPath "$INSTDIR\resources"
    File /r "${STAGE_DIR}\resources\*.*"
  !endif

  SetOutPath "$INSTDIR"
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  ; Start Menu & Desktop shortcuts
  CreateDirectory "$SMPROGRAMS\${PRODUCT_NAME}"
  CreateShortcut "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk" "$INSTDIR\lmcode-desktop.exe" "" "$INSTDIR\lmcode-desktop.exe" 0
  CreateShortcut "$SMPROGRAMS\${PRODUCT_NAME}\Uninstall ${PRODUCT_NAME}.lnk" "$INSTDIR\Uninstall.exe"
  CreateShortcut "$DESKTOP\${PRODUCT_NAME}.lnk" "$INSTDIR\lmcode-desktop.exe" "" "$INSTDIR\lmcode-desktop.exe" 0

  ; Add/Remove Programs registration (HKCU, zero UAC elevation required)
  WriteRegStr HKCU "${UNINST_REG_KEY}" "DisplayName" "${PRODUCT_NAME}"
  WriteRegStr HKCU "${UNINST_REG_KEY}" "DisplayVersion" "${PRODUCT_VERSION}"
  WriteRegStr HKCU "${UNINST_REG_KEY}" "Publisher" "${PRODUCT_PUBLISHER}"
  WriteRegStr HKCU "${UNINST_REG_KEY}" "URLInfoAbout" "${PRODUCT_WEB_SITE}"
  WriteRegStr HKCU "${UNINST_REG_KEY}" "DisplayIcon" "$INSTDIR\lmcode-desktop.exe"
  WriteRegStr HKCU "${UNINST_REG_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_REG_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "${UNINST_REG_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_REG_KEY}" "NoRepair" 1
SectionEnd

Section "Uninstall"
  nsExec::ExecToStack 'taskkill /IM lmcode-desktop.exe /F'
  Delete "$DESKTOP\${PRODUCT_NAME}.lnk"
  Delete "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk"
  Delete "$SMPROGRAMS\${PRODUCT_NAME}\Uninstall ${PRODUCT_NAME}.lnk"
  RMDir "$SMPROGRAMS\${PRODUCT_NAME}"

  Delete "$INSTDIR\lmcode-desktop.exe"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir /r "$INSTDIR\resources"
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "${UNINST_REG_KEY}"
SectionEnd
