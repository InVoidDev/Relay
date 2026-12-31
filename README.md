<p align="center">
  <img src="assets/relay-icon.svg" alt="Relay" width="100">
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/relay-name-dark.svg">
    <img src="assets/relay-name-light.svg" alt="Relay" height="40">
  </picture>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Linux-414141?logo=linux&logoColor=white" alt="Linux">
  <img src="https://img.shields.io/badge/Windows-0078D4?logo=data:image/svg%2Bxml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI+PHBhdGggZmlsbD0id2hpdGUiIGQ9Ik0wIDBoMTF2MTFIMHpNMTMgMGgxMXYxMUgxM3pNMCAxM2gxMXYxMUgwek0xMyAxM2gxMXYxMUgxM3oiLz48L3N2Zz4=" alt="Windows">
  <img src="https://img.shields.io/badge/macOS-414141?logo=apple&logoColor=white" alt="macOS">
</p>

<p align="center">
  <strong>One editor. Every machine.</strong>
</p>

<p align="center">
  A fast, native, remote-first text editor.
</p>

## About

Relay is a lightweight, native text editor written in Rust,
designed for working seamlessly across local and remote machines.

Edit files, manage multiple SSH connections, run commands,
and organize your workspaces from a single interface.

Inspired by the simplicity of Sublime Text, Relay focuses on
performance, privacy, and a distraction-free editing experience.

Relay is currently in **alpha**. Expect rough edges, and keep backups of
important files.

## Installation

### Download

Download the build for your operating system from the
[GitHub Releases](https://github.com/InVoidDev/Relay/releases) page.

| System | Package | Requirements |
|---|---|---|
| Linux | `.deb`, or `.tar.gz` for any distribution | x86-64, glibc 2.28 or newer, Wayland or X11 |
| Windows | `.zip` with a standalone `relay.exe` | x86-64, Windows 10 or newer |
| macOS | `.dmg` for Apple Silicon and Intel | macOS 11 or newer |

All of them need a graphics driver with OpenGL 2.1 or OpenGL ES 2.0.

To install the `.tar.gz` for your user only:

```bash
tar -xzf relay-*-linux-x86_64.tar.gz -C ~/.local --strip-components=1
```

The builds are not signed yet. On macOS, open Relay once, then allow it under
**System Settings → Privacy & Security**. On Windows, choose
**More info → Run anyway** if SmartScreen asks.

### Build from source

Make sure [Rust](https://rustup.rs) 1.96 or newer is installed on your system,
along with the platform dependencies:

- **Linux**: a C compiler, `pkg-config`, and the D-Bus headers
  (`libdbus-1-dev` on Debian and Ubuntu, `dbus-devel` on Fedora, `dbus` on Arch)
- **Windows**: the Visual Studio Build Tools with the C++ workload
- **macOS**: the Xcode Command Line Tools

```bash
git clone https://github.com/InVoidDev/Relay.git
cd Relay
cargo build --release -p relay
```

Run Relay on Linux or macOS:

```bash
./target/release/relay
```

On Windows:

```powershell
.\target\release\relay.exe
```

## License

Relay is released under the [MIT License](LICENSE). You are free to use, change
and share it, as long as you keep the copyright notice.
