; Tauri NSIS installer hooks (bundle.windows.nsis.installerHooks).
;
; The MCP sidecar (flyonthewall-mcp.exe) is spawned directly by Claude Desktop
; and keeps running even when our app is closed. A running exe is write-locked
; on Windows, so both install (auto-update or reinstall) and uninstall fail
; with "Error opening file for writing" unless it is stopped first. The stock
; Tauri template only handles the main app process.

; An update starts this installer while the old app is still closing. For a
; second or two after it exits, Windows reports its exe as in use by a process
; nobody may stop. The stock template checks once and then aborts with
; "Insufficient permissions to close Fly on the Wall"
; (tauri-apps/tauri#16277), so wait here until that has passed.
;
; Updating: until the exe has been free for 3 s in a row (it can look free for
; a moment in between). Otherwise: only while Windows denies access, so an app
; that is simply open still gets the template's prompt at once. At most 20 s,
; then the template's own check decides.
!macro FOTW_WAIT_FOR_APP_EXIT
  Push $0
  Push $1
  Push $2
  Push $3
  Push $4
  Push $5
  Push $6
  StrCpy $4 0 ; checks done
  StrCpy $5 0 ; checks in a row that found the exe free
  ${Do}
    StrCpy $0 1
    StrCpy $3 0
    !insertmacro RestartManager_StartSession $6
    ${If} $6 != ""
      !insertmacro RestartManager_RegisterFile $6 "$INSTDIR\${MAINBINARYNAME}.exe"
      ${If} $0 = 0
        System::Call 'RSTRTMGR::RmGetList(p r6, *i .r1, *i 0, p 0, *i .r3) i .r0'
      ${EndIf}
      !insertmacro RestartManager_EndSession $6
    ${EndIf}
    ; 0 = free, 234 (ERROR_MORE_DATA) = in use, anything else = can't tell
    ${If} $0 = 0
      IntOp $5 $5 + 1
      ${If} $UpdateMode <> 1
      ${OrIf} $5 >= 12
        ${ExitDo}
      ${EndIf}
    ${ElseIf} $0 = 234
      StrCpy $5 0
      IntOp $3 $3 & 1 ; RmRebootReasonPermissionDenied
      ${If} $UpdateMode <> 1
      ${AndIf} $3 = 0
        ${ExitDo}
      ${EndIf}
    ${Else}
      ${ExitDo}
    ${EndIf}
    IntOp $4 $4 + 1
    Sleep 250
  ${LoopUntil} $4 >= 80
  Pop $6
  Pop $5
  Pop $4
  Pop $3
  Pop $2
  Pop $1
  Pop $0
!macroend

!macro NSIS_HOOK_PREINSTALL
  nsExec::Exec 'taskkill /F /IM flyonthewall-mcp.exe /T'
  Pop $0
  !insertmacro FOTW_WAIT_FOR_APP_EXIT
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  nsExec::Exec 'taskkill /F /IM flyonthewall-mcp.exe /T'
  Pop $0
!macroend
