# Notification registration source

The existing Tauri NSIS and MSI builders reference `notification-hooks.nsh` and
`notifications.wxs` through supported `installerHooks`, `fragmentPaths`, and
`componentRefs` configuration. Application startup does not execute either.

Product AUMID is `com.meetily.ai`; its dedicated COM CLSID is
`{710D84A8-3814-4D69-9EB0-3C349D931A14}`. Keep these aligned with
`src/notifications/windows.rs`. The quoted LocalServer32 executable route starts
the existing application with `--notification-com-server`. COM supplies the
activation to its factory; activation arguments never become shell commands.
The existing Tauri Start Menu shortcut already carries the product AUMID.

NSIS registration is per-user. RegOpenKeyEx distinguishes absent keys from
access failure. Every existing key, including an empty key, must prove product
and executable ownership. Uninstall also checks installer/version ownership, so
an older install cannot delete a newer registration.

MSI embeds `notification-registration.js` relative to the fragment with
`$(sys.SOURCEFILEDIR)`. Preparation reads only registry metadata and captures the
resolved main executable (`[#Path]`), ProductCode, and known value snapshot into
CustomActionData. Deferred actions never query mutable installation properties.
Actual identity writes run deferred, with their rollback action scheduled first.
Rollback-disabled installation is refused. Each action uses checked return codes;
rollback failures propagate rather than claiming successful restoration.

Fresh MSI registration requires both identity keys absent at execution. Empty,
foreign, or ambiguously typed keys are refused. A previously managed MSI at the
same executable location may be observed during preparation, but is never taken
over while its keys still exist. Tauri CLI2.11.1 removes the previous product
`afterInstallInitialize`; registration runs after `InstallFiles` and rechecks
absence, so a normal early major upgrade can recreate its registration. The old
MSI transaction owns restoring its old registration if that upgrade rolls back.
Uninstall runs before `RemoveFiles`, and checks executable/ProductCode ownership
again before modifying known values. Extra values, defaults, and subkeys are
preserved. The separate stable MSI component marker uses ordinary transactional
Registry tables and does not grant notification authority.

The script actions match the package's x86 versus64-bit architecture. Source
registration is prepared for NSIS and MSI. The fragment compiled/linked in a
synthetic x64 WiX3.14.1 harness and its actual sequence/action tables were read
without executing the MSI. Full production package compilation and real
install/upgrade/uninstall behavior remain unverified on Windows. In particular,
Windows JScript/Automation availability, WMI/provider behavior, interactive-user
identity under elevated installer contexts, and live/cold activation need native
acceptance. No host registry or installed application was modified in this task.

Run the isolated synthetic source tests directly (no installer or registry API):

```text
node scripts/test-msi-notifications.cjs
```

They execute the actual action bodies in a Node VM with in-memory Automation
objects, adapting only JScript's indexed COM property setter syntax. Tests inject
failure after each install write and each uninstall mutation, exercise both
rollback paths, verify foreign/newer ownership and extra metadata preservation,
and model the pinned Tauri early-major-upgrade sequence. They do not establish
that a native MSI package compiled or that Windows displayed a banner.

Production package compilation, actual installer execution, registry writes, shortcut
changes, Windows banner visibility/DND, live COM activation, and cold-start
activation are **NOT RUN**. Successful WinRT Show means submitted; banner
visibility remains unknown.

Source references:

- [Tauri CLI2.11.1 MSI template](https://raw.githubusercontent.com/tauri-apps/tauri/tauri-cli-v2.11.1/crates/tauri-bundler/src/bundle/windows/msi/main.wxs)
- [Microsoft rollback custom actions](https://learn.microsoft.com/en-us/windows/win32/msi/rollback-custom-actions)
- [Microsoft StdRegProv EnumValues](https://learn.microsoft.com/en-us/previous-versions/windows/desktop/regprov/enumvalues-method-in-class-stdregprov)
