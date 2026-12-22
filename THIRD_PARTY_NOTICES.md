# Third-Party Notices

This project makes use of the following third-party open-source software and runtimes:

## Bundled External Tools (Invoked as Separate Processes)

1. **EasyTier** (`easytier-core`, `easytier-cli`)
   - Repository: https://github.com/EasyTier/EasyTier
   - License: **LGPL-3.0**
   - Windows builds run an independent, replaceable `easytier-core.exe` process (`--no-tun --use-smoltcp`) for direct P2P networking. The CLI is the upstream 2.6.4 build.
   - UU Lite modified EasyTier [v2.6.4](https://github.com/EasyTier/EasyTier/tree/v2.6.4) on 2026-12-17. The Windows core tolerates late STUN responses and oversized UDP datagrams. It starts UDP hole punching earlier during direct-only startup. The version suffix is `uulite-nat3.2`.
   - The Windows installer includes the LGPL text, the complete patch and its build script under `licenses`. The source archive is available alongside the Windows test installer. The core can be replaced without rebuilding UU Lite.

2. **Microsoft Edge WebView2 Runtime Bootstrapper** (`MicrosoftEdgeWebview2Setup.exe` & `WebView2Loader.dll`)
   - Source: Microsoft Corporation (https://developer.microsoft.com/microsoft-edge/webview2/)
   - License: Microsoft WebView2 Runtime Distribution Terms

## Rust Crate Dependencies (MIT / Apache-2.0 / BSD / ISC / Zlib)

- `quinn` / `rustls` / `rcgen` — QUIC & TLS 1.3 transport
- `tokio` / `axum` / `reqwest` — Async runtime, local control API & signaling server
- `tao` / `wry` — Native Win32 windowing & WebView2 shell
- `windows` / `windows-sys` / `windows-service` — Win32, DXGI, D3D11, Media Foundation & WASAPI bindings
- `jpeg-encoder` / `zune-jpeg` / `lz4_flex` — Multi-core dirty-tile codecs
- `sha2` / `subtle` / `rand` / `clap` / `serde` — Cryptography, CLI & serialization

## Virtual Display Driver (MttVDD) 26.12.3

The Windows installer includes the [upstream x64 driver-only package](https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/tag/26.12.3) for optional headless host support. The driver archive is stored at `installer/vdd/MttVDD-26.12.3-x64.zip` and verified during packaging. The driver is staged only when the host administrator selects this option. Windows retains the staged driver in its driver store after the temporary display is removed.

Copyright (c) 2024 Virtual Display. MIT license, reproduced in `installer/vdd/LICENSE.txt` and installed as `licenses/MttVDD-LICENSE.txt`.
