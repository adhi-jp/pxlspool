AllowSkipFiles off

!define PXL_RUNNING "pxlspool is still running and may be recording. Stop the recording and close pxlspool, then retry."

Var PxlUpdateLock
Var PxlRetries

!macro PxlUnlock
  System::Call 'kernel32::UnlockFile(p $PxlUpdateLock, i 0, i 0, i 1, i 0)'
  System::Call 'kernel32::CloseHandle(p $PxlUpdateLock)'
  StrCpy $PxlUpdateLock ""
!macroend

!macro PxlRetry phase
  IntOp $PxlRetries $PxlRetries - 1
  ${If} $PxlRetries > 0
    Sleep 100
    Goto pxl_${phase}_try
  ${EndIf}
  MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "Setup could not update the files. Close pxlspool and wait for pxlspool-cli and any other update to finish, then retry. If you cancel, run Setup again before starting pxlspool." /SD IDCANCEL IDRETRY pxl_${phase}_retry
  ${If} $PxlUpdateLock != ""
    !insertmacro PxlUnlock
  ${EndIf}
  SetErrorLevel 2
  Abort "Run Setup again before starting pxlspool."
!macroend

; Closing is left to the CLI, because the template would kill the app and lose a recording.
!macro PxlCloseApp
pxl_close_try:
  nsis_tauri_utils::FindProcessCurrentUser "${MAINBINARYNAME}.exe"
  Pop $0
  ${If} $0 = 0
    ; The CLI can wait 10 seconds for the connection and 10 more for the exit. The result does not
    ; matter, because an old or missing CLI cannot close the app either.
    nsExec::Exec /TIMEOUT=30000 '"$INSTDIR\pxlspool-cli.exe" quit'
    Pop $0
    nsis_tauri_utils::FindProcessCurrentUser "${MAINBINARYNAME}.exe"
    Pop $0
    ${If} $0 = 0
      MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "${PXL_RUNNING}" /SD IDCANCEL IDRETRY pxl_close_try
      SetErrorLevel 2
      Abort "pxlspool is still running."
    ${EndIf}
  ${EndIf}
!macroend

; The next page can run the uninstaller of 0.4.1 or earlier, which would end a recording.
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE PxlLeaveWelcome
Function PxlLeaveWelcome
  StrCpy $PxlRetries 1
pxl_welcome_try:
  ; Windows allows no write access to a running program. The plugin that finds processes is not
  ; available this early in the script.
  System::Call 'kernel32::CreateFileW(w "$INSTDIR\pxlspool.exe", i 0x40000000, i 7, p 0, i 3, i 0, p 0) p.r0 ?e'
  Pop $1
  ${If} $0 P<> -1
    System::Call 'kernel32::CloseHandle(p r0)'
  ${ElseIf} $1 = 32
    ${If} $PxlRetries > 0
      StrCpy $PxlRetries 0
      nsExec::Exec /TIMEOUT=30000 '"$INSTDIR\pxlspool-cli.exe" quit'
      Pop $0
      Goto pxl_welcome_try
    ${EndIf}
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "${PXL_RUNNING}" /SD IDCANCEL IDRETRY pxl_welcome_try
    Abort
  ${EndIf}
FunctionEnd

!macro NSIS_HOOK_PREINSTALL
  StrCpy $PxlUpdateLock ""
pxl_prepare_retry:
  StrCpy $PxlRetries 20
pxl_prepare_try:
  ; On every try, because a CLI command that is still running can start the app. No lock is held here.
  !insertmacro PxlCloseApp
  ; Detect a running CLI before replacing the main program. Never stop the CLI.
  System::Call 'kernel32::CreateFileW(w "$INSTDIR\pxlspool-cli.exe", i 0x40000000, i 7, p 0, i 3, i 0, p 0) p.r0 ?e'
  Pop $1
  ${If} $0 P<> -1
    System::Call 'kernel32::CloseHandle(p r0)'
  ${ElseIf} $1 <> 2
  ${AndIf} $1 <> 3
    Goto pxl_busy
  ${EndIf}

  ; Only use an existing update directory. Reject a reparse point.
  System::Call 'kernel32::GetFileAttributesW(w "$INSTDIR\.update") i.r0 ?e'
  Pop $1
  ${If} $0 = -1
    ${If} $1 = 2
    ${OrIf} $1 = 3
      Goto pxl_ready
    ${EndIf}
    Goto pxl_busy
  ${EndIf}
  IntOp $0 $0 & 0x410
  StrCmp $0 16 0 pxl_busy

  ; Lock the first byte to exclude the app's whole-file lock until publication.
  System::Call 'kernel32::CreateFileW(w "$INSTDIR\.update\lock", i 0x40000000, i 7, p 0, i 4, i 0x00200000, p 0) p.r0'
  ${If} $0 P= -1
    Goto pxl_busy
  ${EndIf}
  System::Call 'kernel32::LockFile(p r0, i 0, i 0, i 1, i 0) i.r1'
  ${If} $1 = 0
    System::Call 'kernel32::CloseHandle(p r0)'
    Goto pxl_busy
  ${EndIf}
  StrCpy $PxlUpdateLock $0

  ; Start a new file even after an interrupted setup. Write just the ASCII version.
  System::Call 'kernel32::DeleteFileW(w "$INSTDIR\.update\installed.tmp")'
  System::Call 'kernel32::CreateFileW(w "$INSTDIR\.update\installed.tmp", i 0x40000000, i 0, p 0, i 1, i 0, p 0) p.r0'
  ${If} $0 P<> -1
    StrLen $1 "${VERSION}"
    System::Call 'kernel32::WriteFile(p r0, m "${VERSION}", i r1, *i .r2, p 0) i.r3'
    System::Call 'kernel32::CloseHandle(p r0)'
    ${If} $3 <> 0
    ${AndIf} $2 = $1
      Goto pxl_ready
    ${EndIf}
  ${EndIf}
  !insertmacro PxlUnlock
pxl_busy:
  !insertmacro PxlRetry prepare
pxl_ready:
!macroend

!macro NSIS_HOOK_POSTINSTALL
  StrCmp $PxlUpdateLock "" pxl_done
pxl_publish_retry:
  StrCpy $PxlRetries 20
pxl_publish_try:
  ; Keep the previous marker intact until all files have been installed.
  System::Call 'kernel32::MoveFileExW(w "$INSTDIR\.update\installed.tmp", w "$INSTDIR\.update\installed", i 9) i.r0'
  StrCmp $0 0 0 pxl_published
  !insertmacro PxlRetry publish
pxl_published:
  !insertmacro PxlUnlock
pxl_done:
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro PxlCloseApp
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ; The files of a prepared update. The template could not remove its folder while they were there.
  RMDir /r "$INSTDIR\.update"
  RMDir "$INSTDIR"
!macroend
