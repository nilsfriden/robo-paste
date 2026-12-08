# <img src="assets/icon.svg" width="40" alt=""> Robo-Paste

Robocopy from Explorer's right-click menu, with resume after a restart and
checksum verification. 64-bit Windows 10/11, Rust + egui. Copying needs no
admin rights. The window follows Windows between dark and light.

![Robo-Paste](docs/preview.png)

- **Robo-Paste here**: Ctrl+C files, right-click the destination. Copying
  starts at once.
- **Robocopy to…**: right-click files or folders, then pick a destination.
- Both are in Windows 11's short menu. For drives, use "Show more options".

It only copies: it never moves or mirrors, and asks before replacing files.

## Download

Get `robo-paste-vX.Y.Z.exe` from the [latest release](https://github.com/nilsfriden/robo-paste/releases/latest),
open it and click **Add to right-click menu**. The exe isn't signed, so Windows
SmartScreen may warn the first time.

Windows 11 only shows signed packages in its short menu, so setup asks for
administrator permission once, to trust Robo-Paste's certificate (added to the
PC's Trusted People store). Its private key was deleted after signing. Say no
and the entries are under "Show more options" instead. **Remove from
right-click menu**, under Options, takes out the menu and the certificate.

**Updating:** open the new version and click **Update right-click menu**.

## How it works

- Robocopy copies everything under 1 GB. Bigger files use a built-in copier
  with a checkpoint about every 5 seconds, because robocopy /Z started over
  after being killed (tested on Windows 11 build 26300). Big files that are
  encrypted, sparse, compressed, cloud-only or have extra data streams still
  go to robocopy, so they restart from zero.
- Verification reads both sides back, bypassing Windows' file cache, and
  compares XXH3-128 checksums. They are written to the log.
- A startup entry exists only while a copy is running.
- If a drive disappears, or its letter now belongs to another drive, it waits.

Jobs, logs and settings: `%LOCALAPPDATA%\RoboPaste`.
Installed program: `%LOCALAPPDATA%\Programs\RoboPaste`.

## Build

    cargo build --release -p robopaste-menu    (copy RoboPasteMenu.dll to menu\out)
    menu\package.ps1                           (only if AppxManifest.xml changed)
    cargo test
    cargo build --release

The short menu needs a signed package. package.ps1 signs it with a new one-off
certificate and deletes the key. Setup asks for administrator permission once,
to trust that certificate; removing the menu removes it again.

Use a short folder path; the Microsoft linker fails on very long ones.

## License

MIT, see [LICENSE](LICENSE). The bundled fonts, Jost and JetBrains Mono, are under
the SIL Open Font License (texts in `assets/fonts`).
