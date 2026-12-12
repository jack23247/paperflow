# Vendored Pdfium

The API binds to the Pdfium C library at run time
(`crates/api/src/pdfium.rs` searches `PDFIUM_LIB_PATH`, then
`vendor/pdfium/lib`, then the executable directory, the working directory,
and finally the system library).

## Version pin: 8179 — do not upgrade casually

`pdfium-render` 0.9.x with `pdfium_latest` binds dylibs from the
**8179** release series (PDFium 160.0.8179.0 — see `VERSION` here). Other
builds (e.g. 8125, 8206) segfault on real-world documents with this crate
version. Keep the vendored binary and the Docker image on the same 8179
series.

## Provenance

Prebuilt binaries come from the `bblanchon/pdfium-binaries` project, tag
`chromium/8179`:
<https://github.com/bblanchon/pdfium-binaries/releases/tag/chromium/8179>

| Platform | Archive |
| --- | --- |
| Linux x64 | `pdfium-linux-x64.tgz` |
| Linux musl x64 | `pdfium-linux-musl-x64.tgz` |
| macOS arm64 | `pdfium-mac-arm64.tgz` |
| macOS x64 | `pdfium-mac-x64.tgz` |
| Windows x64 | `pdfium-win-x64.tgz` |

Extract the platform's shared library into `lib/` (this directory is
gitignored — the archive itself is not committed):

```sh
# example: macOS arm64 development checkout
curl -L -o /tmp/pdfium.tgz \
  https://github.com/bblanchon/pdfium-binaries/releases/download/chromium/8179/pdfium-mac-arm64.tgz
tar -xzf /tmp/pdfium.tgz -C lib --strip-components=1
```

The library file names are `libpdfium.dylib` (macOS), `libpdfium.so`
(Linux) and `pdfium.dll` (Windows). The archives also carry the upstream
license texts under `licenses/`, which ship with every distribution and
must stay tracked.

The Docker runtime image installs the Linux x64 build the same way (see
`docker/`).