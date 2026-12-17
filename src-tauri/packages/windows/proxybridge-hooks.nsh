; ProxyBridge / WinDivert lifecycle cleanup, SHA-256 skip/sync, and reboot-fallback macros.
; Included by src-tauri/packages/windows/installer.nsi to keep upstream template diffs minimal.

Var ProxyBridgeRebootRequired
Var KeepProxyBridge

!macro ProxyBridgeLangStrings
  !ifdef LANG_ENGLISH
    LangString proxyBridgeRebootInstall ${LANG_ENGLISH} "Some ProxyBridge/WinDivert driver files are currently in use by another process and have been scheduled for replacement on the next Windows reboot.$\r$\n$\r$\nPlease restart your computer before launching ${PRODUCTNAME}.$\r$\nLog: $TEMP\clash-verge-proxybridge-maintenance.log"
    LangString proxyBridgeRebootUninstall ${LANG_ENGLISH} "Some ProxyBridge/WinDivert driver files are currently in use and have been scheduled for removal on the next Windows reboot.$\r$\nLog: $TEMP\clash-verge-proxybridge-maintenance.log"
    LangString proxyBridgeSyncFailed ${LANG_ENGLISH} "Failed to update ProxyBridge/WinDivert files safely (code $0). Previous files were preserved where possible.$\r$\nSee log for details: $TEMP\clash-verge-proxybridge-maintenance.log"
  !endif
  !ifdef LANG_SIMPCHINESE
    LangString proxyBridgeRebootInstall ${LANG_SIMPCHINESE} "部分 ProxyBridge/WinDivert 驱动文件正被其他进程占用，已安排在下次重启 Windows 时自动完成替换。$\r$\n$\r$\n为避免新旧组件混用，请在重启计算机后再启动 ${PRODUCTNAME}。$\r$\n日志：$TEMP\clash-verge-proxybridge-maintenance.log"
    LangString proxyBridgeRebootUninstall ${LANG_SIMPCHINESE} "部分 ProxyBridge/WinDivert 驱动文件正被占用，已安排在下次重启 Windows 时自动清理。$\r$\n日志：$TEMP\clash-verge-proxybridge-maintenance.log"
    LangString proxyBridgeSyncFailed ${LANG_SIMPCHINESE} "安全更新 ProxyBridge/WinDivert 文件失败（错误码 $0），已尽可能保留原版本文件。$\r$\n详细日志：$TEMP\clash-verge-proxybridge-maintenance.log"
  !endif
  !ifdef LANG_RUSSIAN
    LangString proxyBridgeRebootInstall ${LANG_RUSSIAN} "Некоторые файлы драйвера ProxyBridge/WinDivert заняты другим процессом и будут заменены при следующей перезагрузке Windows.$\r$\n$\r$\nПерезагрузите компьютер перед запуском ${PRODUCTNAME}.$\r$\nЖурнал: $TEMP\clash-verge-proxybridge-maintenance.log"
    LangString proxyBridgeRebootUninstall ${LANG_RUSSIAN} "Некоторые файлы драйвера ProxyBridge/WinDivert заняты и будут удалены при следующей перезагрузке Windows.$\r$\nЖурнал: $TEMP\clash-verge-proxybridge-maintenance.log"
    LangString proxyBridgeSyncFailed ${LANG_RUSSIAN} "Не удалось безопасно обновить файлы ProxyBridge/WinDivert (код $0). Предыдущие файлы сохранены, где возможно.$\r$\nЖурнал: $TEMP\clash-verge-proxybridge-maintenance.log"
  !endif
  !ifdef LANG_VIETNAMESE
    LangString proxyBridgeRebootInstall ${LANG_VIETNAMESE} "Một số tệp trình điều khiển ProxyBridge/WinDivert đang được tiến trình khác sử dụng và đã được lên lịch thay thế khi khởi động lại Windows.$\r$\n$\r$\nVui lòng khởi động lại máy tính trước khi mở ${PRODUCTNAME}.$\r$\nNhật ký: $TEMP\clash-verge-proxybridge-maintenance.log"
    LangString proxyBridgeRebootUninstall ${LANG_VIETNAMESE} "Một số tệp trình điều khiển ProxyBridge/WinDivert đang được sử dụng và đã được lên lịch xóa khi khởi động lại Windows.$\r$\nNhật ký: $TEMP\clash-verge-proxybridge-maintenance.log"
    LangString proxyBridgeSyncFailed ${LANG_VIETNAMESE} "Không thể cập nhật an toàn các tệp ProxyBridge/WinDivert (mã $0). Các tệp cũ đã được giữ lại nếu có thể.$\r$\nNhật ký: $TEMP\clash-verge-proxybridge-maintenance.log"
  !endif
!macroend

Function EnsureProxyBridgeMaintExe
  InitPluginsDir
  ${IfNot} ${FileExists} "$PLUGINSDIR\clash-verge-maint.exe"
    File "/oname=$PLUGINSDIR\clash-verge-maint.exe" "${MAINBINARYSRCPATH}"
  ${EndIf}
FunctionEnd

!macro ProxyBridgePreCleanupAlways
  Call EnsureProxyBridgeMaintExe
  System::Call 'kernel32::GetCurrentProcessId() i .r1'
  DetailPrint "Preparing ProxyBridge/WinDivert cleanup..."
  nsExec::ExecToLog '"$PLUGINSDIR\clash-verge-maint.exe" --application-proxy-maintenance prepare-cleanup --install-dir "$INSTDIR" --owner-pid $1 --log-file "$TEMP\clash-verge-proxybridge-maintenance.log"'
  Pop $0
  ${If} $0 != 0
    DetailPrint "ProxyBridge pre-cleanup returned $0"
  ${EndIf}
!macroend

!macro ProxyBridgePreCleanupIfPresent
  ${If} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
  ${OrIf} ${FileExists} "$INSTDIR\resources\proxybridge\ProxyBridgeCore.dll"
  ${OrIf} ${FileExists} "$INSTDIR\resources\proxybridge\WinDivert64.sys"
    !insertmacro ProxyBridgePreCleanupAlways
  ${EndIf}
!macroend

!macro ProxyBridgeReleaseLock
  IfFileExists "$INSTDIR\resources\proxybridge\.maintenance-lock" 0 +2
    Delete "$INSTDIR\resources\proxybridge\.maintenance-lock"
!macroend

!macro InstallResourceFile relpath srcpath
  !ifdef _PB_LEAF
    !undef _PB_LEAF
  !endif
  !searchparse /noerrors "${relpath}" "resources\proxybridge\" _PB_LEAF
  !ifdef _PB_LEAF
    !if "${_PB_LEAF}" != ""
      !ifndef PROXYBRIDGE_BUNDLED_INSTALL
        !define PROXYBRIDGE_BUNDLED_INSTALL 1
      !endif
      InitPluginsDir
      CreateDirectory "$PLUGINSDIR\proxybridge-stage"
      File /a "/oname=$PLUGINSDIR\proxybridge-stage\${_PB_LEAF}" "${srcpath}"
    !else
      File /a "/oname=${relpath}" "${srcpath}"
    !endif
  !else
    File /a "/oname=${relpath}" "${srcpath}"
  !endif
!macroend

!macro ProxyBridgeSyncFiles
  Call EnsureProxyBridgeMaintExe
  DetailPrint "Syncing Clash Verge and ProxyBridge/WinDivert files (SHA-256 verified)..."
  nsExec::ExecToLog '"$PLUGINSDIR\clash-verge-maint.exe" --application-proxy-maintenance sync-files --install-dir "$INSTDIR" --main-exe "$PLUGINSDIR\clash-verge-maint.exe" --stage-dir "$PLUGINSDIR\proxybridge-stage" --log-file "$TEMP\clash-verge-proxybridge-maintenance.log"'
  Pop $0
  ${If} $0 == 0
    DetailPrint "ProxyBridge/WinDivert files synchronized cleanly."
  ${ElseIf} $0 == 30
    StrCpy $ProxyBridgeRebootRequired 1
    SetRebootFlag true
    DetailPrint "ProxyBridge/WinDivert update scheduled for next reboot."
    ${IfNot} ${Silent}
    ${AndIf} $PassiveMode <> 1
      MessageBox MB_OK|MB_ICONINFORMATION "$(proxyBridgeRebootInstall)" /SD IDOK
    ${EndIf}
  ${Else}
    DetailPrint "ProxyBridge/WinDivert file sync failed (code $0)."
    !insertmacro ProxyBridgeReleaseLock
    ${IfNot} ${Silent}
    ${AndIf} $PassiveMode <> 1
      MessageBox MB_OK|MB_ICONSTOP "$(proxyBridgeSyncFailed)" /SD IDOK
    ${EndIf}
    SetErrorLevel $0
    Abort "$(proxyBridgeSyncFailed)"
  ${EndIf}
!macroend

!macro UninstallResourceFile relpath
  !ifdef _PB_UN_LEAF
    !undef _PB_UN_LEAF
  !endif
  !searchparse /noerrors "${relpath}" "resources\proxybridge\" _PB_UN_LEAF
  !ifdef _PB_UN_LEAF
    !if "${_PB_UN_LEAF}" != ""
      ; Handled by ProxyBridgeUninstallCleanup (ownership-verified driver unload + retry / reboot fallback).
    !else
      Delete "$INSTDIR\${relpath}"
    !endif
  !else
    Delete "$INSTDIR\${relpath}"
  !endif
!macroend

!macro ProxyBridgeUninstallCleanup
  ${If} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
    CopyFiles /SILENT "$INSTDIR\${MAINBINARYNAME}.exe" "$TEMP\clash-verge-uninst-maint.exe"
    System::Call 'kernel32::GetCurrentProcessId() i .r1'
    StrCpy $R9 '"$TEMP\clash-verge-uninst-maint.exe" --application-proxy-maintenance cleanup-uninstall --install-dir "$INSTDIR" --owner-pid $1 --log-file "$TEMP\clash-verge-proxybridge-maintenance.log"'
    ${If} $KeepProxyBridge = 1
    ${OrIf} $UpdateMode = 1
      StrCpy $R9 '$R9 --keep-proxybridge'
    ${EndIf}
    DetailPrint "Cleaning up ProxyBridge/WinDivert resources..."
    nsExec::ExecToLog $R9
    Pop $0
    Delete "$TEMP\clash-verge-uninst-maint.exe"
    ${If} $0 == 30
      SetRebootFlag true
      DetailPrint "ProxyBridge/WinDivert removal scheduled for next reboot."
      ${IfNot} ${Silent}
      ${AndIf} $PassiveMode <> 1
        MessageBox MB_OK|MB_ICONINFORMATION "$(proxyBridgeRebootUninstall)" /SD IDOK
      ${EndIf}
    ${ElseIf} $0 != 0
      DetailPrint "ProxyBridge uninstall cleanup returned $0"
    ${EndIf}
  ${ElseIf} $KeepProxyBridge <> 1
  ${AndIf} $UpdateMode <> 1
    Delete /REBOOTOK "$INSTDIR\resources\proxybridge\ProxyBridgeCore.dll"
    Delete /REBOOTOK "$INSTDIR\resources\proxybridge\WinDivert.dll"
    Delete /REBOOTOK "$INSTDIR\resources\proxybridge\WinDivert64.sys"
    Delete /REBOOTOK "$INSTDIR\resources\proxybridge\WinDivert32.sys"
    Delete /REBOOTOK "$INSTDIR\resources\proxybridge\.pending-reboot.json"
    Delete /REBOOTOK "$INSTDIR\resources\proxybridge\.maintenance-lock"
  ${EndIf}
!macroend

!macro ProxyBridgeFinishPageHelper
  Function FinishPageShow
    ${If} $ProxyBridgeRebootRequired = 1
      SendMessage $mui.FinishPage.Run ${BM_SETCHECK} ${BST_UNCHECKED} 0
      EnableWindow $mui.FinishPage.Run 0
    ${EndIf}
  FunctionEnd

  Function .onGUIEnd
    !insertmacro ProxyBridgeReleaseLock
  FunctionEnd

  Function un.onGUIEnd
    !insertmacro ProxyBridgeReleaseLock
  FunctionEnd
!macroend
