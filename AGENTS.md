# pxlspool — agent instructions

pxlspool is a screen and app recorder for Windows and Linux
(Tauri 2 + SvelteKit + Rust). Read the matching section of
[docs/development.md](docs/development.md) before you build, test or run the
app, and [docs/releasing.md](docs/releasing.md) before you package or publish
a release. Use their commands as written.

- Use pnpm. Edit only this checkout. `%LOCALAPPDATA%\pxlspool-mirror` is a
  disposable build mirror, and each sync overwrites it and deletes extra files.
- Build and test the Linux edition with Linux tools in this checkout, and the
  Windows edition with Windows tools in the mirror. Never run Windows pnpm in
  this checkout. Linux pnpm rejects the `node_modules` it installs.
- In bash, quote Windows command strings with **single quotes**. Double
  quotes collapse `\\` to `\` and break UNC paths.
- Before every commit, run the Windows build gates after a fresh sync.
  `cargo clippy -- -D warnings` and `pnpm check` must stay clean.
- If cargo changes `src-tauri/Cargo.lock` in the mirror, copy it back here
  before the next sync.
- Create the `.pxlspool-build-mirror` marker only after checking that the
  directory is a dedicated, disposable copy.
- `src-tauri/vendor/windows-capture` is a patched copy. Mark every local change
  with `// pxlspool patch:` and follow the [update steps](docs/development.md#vendored-dependency-windows-capture)
  instead of `cargo update`.
- **Temporary rule, not a lasting promise of compatibility:** the app must accept
  the requests of every released CLI, starting with the first version that
  updates itself. A CLI call that starts the app can put an update in place, and
  that old CLI then sends its request to the new app. In `src-tauri/src/ipc_protocol.rs`,
  add fields and commands, but keep the present ones and their meaning. The rule
  holds until the maintainer removes it.
- Do not link to this file from other documents. Put instructions for people
  in `README.md` or `docs/`.
