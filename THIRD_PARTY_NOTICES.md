# Third-Party Notices

This project makes use of the following third-party open-source software and runtimes:

## Bundled External Tools (Invoked as Separate Processes)

1. **EasyTier** (`easytier-core`, `easytier-cli`)
   - Repository: https://github.com/EasyTier/EasyTier
   - License: **LGPL-3.0**
   - Usage: Invoked strictly as an unmodified standalone sidecar process (`--no-tun --use-smoltcp`) for optional P2P/relay overlay networking. Not statically linked into UU Lite binaries; users may replace `easytier-core.exe` / `easytier-cli.exe` with any compatible build.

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
