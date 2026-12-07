# RoboPaste

Robocopy from Explorer's right-click menu, with resume after a restart and
checksum verification. Windows 10/11, Rust + egui, no admin rights.

- **Robo-Paste here**: Ctrl+C files, right-click the destination.
- **Robocopy to...**: right-click files or folders, then pick a destination.
- Both are in Windows 11's short menu. For drives, use "Show more options".

It only copies: it never moves or mirrors, and asks before replacing files.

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
