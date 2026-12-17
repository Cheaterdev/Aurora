# Running Aurora on a NAS

Aurora runs on a Linux NAS as a single static program. This page covers
building that program on a Windows PC.

## Building for Linux

`scripts/build-linux.ps1` builds the Linux x86_64 program on Windows, without
WSL or Docker. It uses [Zig](https://ziglang.org) as the C compiler and linker
through `cargo zigbuild`, and links against musl, so the result has no library
dependencies and runs on any x86_64 Linux.

### What you need

* Rust from <https://rustup.rs>.
* The musl target: `rustup target add x86_64-unknown-linux-musl`.
* cargo-zigbuild: `cargo install --locked cargo-zigbuild`.
* Zig, unpacked into `D:\tools\zig` (either `zig.exe` directly there or in one
  subfolder such as `D:\tools\zig\zig-x86_64-windows-0.17.1`), or anywhere
  else and passed with `-ZigDir`.

The script installs nothing. If a piece is missing it stops and says what to
install.

### Running it

From the repository folder in PowerShell:

```powershell
.\scripts\build-linux.ps1
```

If scripts are blocked on your machine, run it as
`powershell -ExecutionPolicy Bypass -File .\scripts\build-linux.ps1`.

The script:

1. exports the commit with `git archive` into a fresh build folder, so
   uncommitted changes and local files never end up in the program;
2. builds it with
   `cargo zigbuild --release --target x86_64-unknown-linux-musl -p aurora --bin aurora -j 2`,
   with `CARGO_TARGET_DIR` inside the build folder;
3. checks the ELF header: the file must be a 64-bit x86_64 Linux executable;
4. copies it to the output folder as `aurora-<short sha>-linux-x86_64`, with
   `aurora-<short sha>-linux-x86_64.sha256` beside it;
5. deletes the build folder, also when the build failed.

At the end it prints the output path and the SHA-256 checksum. The checksum
file uses the `sha256sum` format, so on the NAS
`sha256sum -c aurora-<short sha>-linux-x86_64.sha256` checks the copy.

A build takes a while: it starts from an empty build folder every time and uses
two jobs to keep the PC usable.

### Options

| Option      | Default                 | Meaning                                                  |
|-------------|-------------------------|----------------------------------------------------------|
| `-Commit`   | `HEAD`                  | Commit, tag or branch to build.                          |
| `-BuildDir` | `D:\aurora-build\linux` | Scratch folder. Must not exist yet; deleted afterwards.  |
| `-OutDir`   | `D:\aurora-build\out`   | Where the program and its `.sha256` file go.             |
| `-ZigDir`   | `D:\tools\zig`          | Folder holding `zig.exe`, directly or in one subfolder.  |

Example: `.\scripts\build-linux.ps1 -Commit v0.2.0 -OutDir E:\releases`.
