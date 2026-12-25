!macro NSIS_HOOK_POSTUNINSTALL
  ; The files of a prepared update. The template could not remove its folder while they were there.
  RMDir /r "$INSTDIR\.update"
  RMDir "$INSTDIR"
!macroend
