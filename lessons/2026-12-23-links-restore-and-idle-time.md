## Links, Restore And Idle Time (2026-12-23)

- Links that leave the app go through one allow list, `EXTERNAL_SCHEMES` (web, mail, phone,
  SMS, WhatsApp, map). `navigation_decision` refuses every other kind, and a "you are leaving
  this site" page is skipped only when its target passes the same list.
- The sidebar and URL-bar pages hold the lasting copy of tab addresses, unload time, feed order
  and notification choices, and send it to the app at every start. A restore that changed only
  the app was undone at the next start; `restore_portable_state` now returns what it applied and
  both pages store it. One wrong tab address refuses the whole backup.
- The cookie filter clicks only a label made entirely of consent words, in a short banner:
  "Decline" at the start of a label is not enough ("Decline invitation").
- `power/SmartTimeout.ps1`: `(Get-UserIdleSeconds / 60)` passes `/ 60` to the function as
  arguments, so seconds were read as minutes. Call it as `((Get-UserIdleSeconds) / 60)`.
- Tests: `src-tauri/src/tests/mod.rs`, `tests/consent.test.js`, `tests/restore.test.js`,
  `tests/save-picker.test.js`, `tests/scripts.test.ps1`; each was watched failing on 0.2.1.
