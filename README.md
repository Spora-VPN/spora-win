# Spora for Windows

Windows client for [Spora](https://github.com/Spora-VPN/spora), a P2P VPN: share your internet connection with a peer, or connect through someone else's. All networking lives in the Rust core; this repo is the Windows service around it and the desktop UI.

- **`spora-wincore`** is a Windows service (`Spora`). It runs the tunnels with the core's `spora-core`, `spora-vpn` (the wintun adapter, routes and DNS, the same code as the CLI's `spora use`) and `spora-service` (device identity, relay access, the diagnostic log and the opt-in telemetry), and serves the UI over a gRPC API on a named pipe ([`proto/spora.proto`](spora-wincore/proto/spora.proto)).
- **`spora-winui`** is the desktop UI, in [Slint](https://slint.dev): a window with the list of connections, a notification-area icon with its flyout, and toasts. It runs unelevated and talks only to the service.

## Build

The core is a sibling checkout: `spora-wincore` depends on its crates by path (`../spora`), at the commit named in [`.github/core-ref`](.github/core-ref).

```bash
git clone https://github.com/Spora-VPN/spora
git clone https://github.com/Spora-VPN/spora-win
git -C spora checkout "$(grep -v '^#' spora-win/.github/core-ref)"
cd spora-win
cargo build
```

You need Rust and `protoc`. The workspace also builds on Linux, where the Windows-only parts are left out: the UI starts the service itself and talks to it over TCP on `[::1]:50051`. That is the quickest way to work on the UI. `SPORA_UI_DEMO=states` (and the other values listed in [`AGENTS.md`](AGENTS.md)) fills it with sample connections, without a service.

The installer is cross-compiled from Linux:

```bash
rustup target add x86_64-pc-windows-gnu
./build-winui.sh --out spora-setup.exe
```

This needs the mingw toolchain (`x86_64-w64-mingw32-windres`), NSIS (`makensis`), curl and unzip. The script downloads [Wintun](https://www.wintun.net/) and checks it against a pinned SHA-256 before putting it in the installer.

A build on Windows uses Spora's production API unless the service's environment sets `SPORA_API`, for example to `http://127.0.0.1:9` (answers nothing).

## Signed releases

`./scripts/release.sh` signs the UI, service, NSIS uninstaller and completed installer on the Linux release host. Each signature must match the configured Certum certificate and have a verified RFC 3161 timestamp before the installer is written to the release directory. The release tag records the SHA-256 of that signed installer. For a signed build outside the release ceremony, use `./build-winui.sh --sign --out spora-setup.exe`.

Install Java with PKCS#11 support, OpenSSL, `osslsigncode`, NSIS 3.08 or newer, and the Jsign CLI JAR. Install Certum's SimplySign Desktop for Linux and log in with the mobile app before signing. The signing key stays on the virtual card. [SimplySign Desktop downloads](https://support.certum.eu/en/software/procertum-smartsign/) · [Jsign downloads](https://ebourg.github.io/jsign/#files)

On the release host, copy [`.env.example`](.env.example) to `.env` in the root of this checkout and set `SPORA_CERTUM_ALIAS`. The template uses the paths below `~/.config/spora-signing`. Adjust them if you stored the signing files elsewhere. `.env` is Git-ignored and uses Bash assignment syntax. When `.env` is absent, signed builds can use exported variables instead.

- `SPORA_RELEASE_DIR` sets where `release.sh` writes `spora-<version>-setup.exe`. It defaults to `~/winshare`. Relative paths are resolved from the checkout root.
- `SPORA_CERTUM_JSIGN_JAR` points to the Jsign CLI JAR by absolute path.
- `SPORA_CERTUM_PKCS11_CONFIG` points to an absolute path to a SunPKCS11 configuration file. Set `library` to the absolute path of the `SimplySignPKCS_64-*.so` installed by SimplySign Desktop. `slotListIndex` selects the virtual card.
- `SPORA_CERTUM_ALIAS` is the private-key alias on that card. List entries with `keytool -list -keystore NONE -storetype PKCS11 -addprovider SunPKCS11 -providerarg "$SPORA_CERTUM_PKCS11_CONFIG"`.
- `SPORA_CERTUM_CERT_CHAIN` points to an absolute path to a PEM file with your public code-signing certificate first, followed by its issuing intermediate certificates. `osslsigncode` uses the host's trusted CA bundle for the signing and timestamp chains.

A SunPKCS11 configuration for the first virtual card looks like this.

```properties
name = SimplySign
library = /absolute/path/to/SimplySignPKCS_64-MS-1.0.20.so
slotListIndex = 0
```

With SimplySign Desktop signed in, run `./scripts/release.sh` from the checkout. Enter the card PIN when prompted. For a PIN-less card, enter any nonempty placeholder as required by the PKCS#11 client. You can also supply `SPORA_CERTUM_PIN` in the environment to skip the PIN prompt. The signing tools need access to Certum for the signing session and timestamp requests. [Certum signing guide](https://files.certum.eu/documents/manual_en/CS-Code_Signing_in_the_Cloud_Signtool_jarsigner_signing.pdf)

## Uninstalling

The uninstaller asks whether to delete Spora's data as well: the device identity and settings, the saved connections, the connection logs of your shares, and the diagnostic logs and records, for every Windows user of the computer. Upgrading never touches that data. A silent uninstall (`/S`) keeps it; add `/DELETEDATA` to delete it too:

```bat
"%ProgramFiles%\Spora\uninstall.exe" /S /DELETEDATA
```

## License

[GPL-3.0](LICENSE), with an additional permission for combining Spora with Wintun: see [NOTICE](NOTICE), which also lists what the installer bundles.
