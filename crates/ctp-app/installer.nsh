; Hooks of the release installer (tauri.conf.json bundle.windows.nsis.installerHooks).
; After an update the exe keeps its path. Explorer re-reads its icon once told the file changed,
; but the taskbar button of a PGC started from a shortcut keeps the old icon: the taskbar caches
; a shortcut's icon by the icon's path (ADR-028). So every version installs its own icon file and
; points PGC's shortcuts at it. Checked by tools/installer-hook-test.ps1.

; Taken at file scope, where __FILEDIR__ is this file's directory, not that of Tauri's script.
!define PGC_ICON_SOURCE "${__FILEDIR__}\icons\icon.ico"

; This version's icon file and the desktop shortcut, for .onGUIEnd: it is compiled here, before
; Tauri defines VERSION and PRODUCTNAME.
Var PgcIcon
Var PgcDesktopLnk

; Points an existing shortcut at an icon file; its target, AUMID and the rest stay. A file that
; does not load as a shortcut is left as it is.
!macro PgcLnkIcon shortcut icon
  ${If} ${FileExists} "${shortcut}"
    !insertmacro ComHlpr_CreateInProcInstance ${CLSID_ShellLink} ${IID_IShellLink} r0 ""
    ${If} $0 P<> 0
      ${IUnknown::QueryInterface} $0 '("${IID_IPersistFile}",.r1)'
      ${If} $1 P<> 0
        ${IPersistFile::Load} $1 '("${shortcut}", ${STGM_READWRITE}).r2'
        ${If} $2 = 0
          ${IShellLink::SetIconLocation} $0 '("${icon}", 0)'
          ${IPersistFile::Save} $1 '("${shortcut}", 1)'
        ${EndIf}
        ${IUnknown::Release} $1 ""
      ${EndIf}
      ${IUnknown::Release} $0 ""
    ${EndIf}
    System::Call 'shell32::SHChangeNotify(i 0x2000, i 0x5, w "${shortcut}", p 0)'
  ${EndIf}
!macroend

; Installs icon-<version>.ico, points the Start-menu and desktop shortcuts and the pins in a
; folder that start PGC at it, then deletes the icon files of older versions.
!macro PgcShortcutIcon startmenu desktop pins
  StrCpy $PgcIcon "$INSTDIR\icon-${VERSION}.ico"
  StrCpy $PgcDesktopLnk "${desktop}"
  File "/oname=$PgcIcon" "${PGC_ICON_SOURCE}"
  !insertmacro PgcLnkIcon "${startmenu}" $PgcIcon
  !insertmacro PgcLnkIcon "${desktop}" $PgcIcon
  FindFirst $R8 $R9 "${pins}\*.lnk"
  ${DoWhile} $R9 != ""
    !insertmacro IsShortcutTarget "${pins}\$R9" "$INSTDIR\${MAINBINARYNAME}.exe"
    Pop $0
    ${If} $0 = 1
      !insertmacro PgcLnkIcon "${pins}\$R9" $PgcIcon
    ${EndIf}
    FindNext $R8 $R9
  ${Loop}
  FindClose $R8
  FindFirst $R8 $R9 "$INSTDIR\icon-*.ico"
  ${DoWhile} $R9 != ""
    ${If} $R9 != "icon-${VERSION}.ico"
      Delete "$INSTDIR\$R9"
    ${EndIf}
    FindNext $R8 $R9
  ${Loop}
  FindClose $R8
!macroend

!macro NSIS_HOOK_POSTINSTALL
  !insertmacro PgcShortcutIcon "$SMPROGRAMS\${PRODUCTNAME}.lnk" "$DESKTOP\${PRODUCTNAME}.lnk" \
    "$APPDATA\Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar"
  System::Call 'shell32::SHChangeNotify(i 0x2000, i 0x5, w "$INSTDIR\${MAINBINARYNAME}.exe", p 0)'
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
!macroend

; The Finish page creates the desktop shortcut after the hook above: point it at the icon too.
Function .onGUIEnd
  ${If} $PgcIcon != ""
    !insertmacro PgcLnkIcon $PgcDesktopLnk $PgcIcon
  ${EndIf}
FunctionEnd

; After Tauri's own checks and deletions, so a cancelled uninstall keeps the icons; its RMDir
; ran while the icon files were still there.
!macro NSIS_HOOK_POSTUNINSTALL
  Delete "$INSTDIR\icon-*.ico"
  RMDir "$INSTDIR"
!macroend
