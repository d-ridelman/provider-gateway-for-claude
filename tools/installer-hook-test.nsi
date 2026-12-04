; Mini installer around crates/ctp-app/installer.nsh for tools/installer-hook-test.ps1: runs the
; hook's shortcut-icon macro on a temporary folder instead of the real Start menu and taskbar.
; makensis /DTAURI_NSIS=<dir> /DVERSION=<v> /DINST=<dir> /DSM=<lnk> /DDESK=<lnk> /DPINS=<dir> /DOUT=<exe>
;          [/DLATE_DESKTOP | /DUNINSTALL]
Unicode true
RequestExecutionLevel user
SilentInstall silent
OutFile "${OUT}"
!define MAINBINARYNAME "app"
!addincludedir "${TAURI_NSIS}"
!include LogicLib.nsh
!include "Win\COM.nsh"
!include "Win\Propkey.nsh"
!include "utils.nsh"
!include "${__FILEDIR__}\..\crates\ctp-app\installer.nsh"

Section
  StrCpy $INSTDIR "${INST}"
  !ifdef UNINSTALL
    !insertmacro NSIS_HOOK_POSTUNINSTALL
  !else
    !insertmacro PgcShortcutIcon "${SM}" "${DESK}" "${PINS}"
    !ifdef LATE_DESKTOP
      ; As the Finish page does after the hook.
      CreateShortcut "${DESK}" "$INSTDIR\${MAINBINARYNAME}.exe"
      Call .onGUIEnd
    !endif
  !endif
SectionEnd
