# proxyone

[![CI](https://github.com/zhuchentong/proxy-one/actions/workflows/ci.yml/badge.svg)](https://github.com/zhuchentong/proxy-one/actions/workflows/ci.yml)

[简体中文](README.md) | English

**proxyone** is a lightweight proxy failover gateway: a single local entry point at `127.0.0.1:8888` that aggregates multiple upstream proxies by priority. When a high-priority upstream goes down, traffic fails over automatically — and switches back once it recovers. Applications only ever point at 8888; no manual reconfiguration needed.

> Typical setup: you already run several proxy clients locally (say `127.0.0.1:8890` and `127.0.0.1:7890`); proxyone aggregates them into one stable entry, always using whichever works, and your apps are configured once.

> 轻量级代理故障切换网关：混合 HTTP/SOCKS5 入口，按优先级聚合多个上游代理，健康检查驱动的自动故障切换。

## Screenshots

<p align="center">
  <img src="images/main-dark.png" width="320" alt="Main window (dark theme)">
  &nbsp;&nbsp;&nbsp;&nbsp;
  <img src="images/settings.png" width="320" alt="Settings page">
</p>
<p align="center"><sub>Left: main window (dark theme, running); right: settings page</sub></p>

## Contents

- [Screenshots](#screenshots)
- [Features](#features)
- [Platform support](#platform-support)
- [Quick start](#quick-start)
- [Graphical interface](#graphical-interface)
- [Chrome extension](#chrome-extension)
- [System proxy](#system-proxy)
- [TUN mode](#tun-mode)
- [Split routing (gfwlist + GeoData)](#split-routing-gfwlist--geodata)
- [Run at login](#run-at-login)
- [Auto-update](#auto-update)
- [Configuration](#configuration)
- [How it works](#how-it-works)
- [Project layout](#project-layout)
- [Building & development](#building--development)
- [Known limitations](#known-limitations)
- [License](#license)

## Features

**Core proxying**

- **Mixed entry port**: one port serves both HTTP proxy (CONNECT / absolute-URI) and SOCKS5 traffic; first-byte protocol sniffing, same mechanism as Clash mixed-port.
- **Transparent failover**: when an upstream dial fails, the router switches to the next upstream in-place *before* forwarding any byte to the client; new connections automatically return to higher-priority upstreams after recovery.
- **Health checks**: periodic active probes with consecutive failure/success hysteresis thresholds to prevent flapping.
- **Upstream authentication**: SOCKS5 RFC 1929 username/password and HTTP Basic, passed through per-upstream as configured.
- **Automatic split routing (optional)**: when enabled, resolves in first-match order: manual rules → gfwlist (including `@@` exceptions) → GeoData (GeoSite CN / GeoIP CN direct, everything else proxied) → upstream priority chain. Off by default; automatically downloads and periodically updates gfwlist and Clash/Mihomo-compatible GeoData, skipping unavailable layers and falling back to the existing behavior; the desktop app provides a dedicated "Split routing" page for the switch, update interval, data sources and loaded status.

**System integration**

- **System proxy takeover**: one click to point the OS proxy at the gateway, with snapshot/restore, crash self-healing, and conflict protection.
- **TUN mode (Linux / Windows)**: transparent IPv4 TCP/DNS capture without per-app proxy settings, plus UDP inside TUN forwarded via SOCKS5 UDP ASSOCIATE (direct with per-platform bypass, or cascaded through a SOCKS5 upstream; HTTP upstreams skipped); automatic loopback-upstream exemption, enable gate and loop watchdog, fail-open on crash.
- **Run at login**: per-user setup, no administrator rights required; paths are self-healed after the executable moves.
- **Auto-update**: built on GitHub Releases; downloads are routed through the gateway itself when running (inheriting upstream failover), with triple integrity checks and atomic replacement.

**Observability & experience**

- **Log page**: full-page log browsing with keyword search and per-level filters (INFO / OK / WARN / ERR).
- **Statistics page**: per-upstream health state, cumulative traffic, live rate and peak (sampled every second).
- **Single portable file**: one self-contained Rust binary with a native egui/eframe GUI; the proxy entry forwards TCP, and TUN mode also supports IPv4 TCP/DNS/UDP.
- **Dark & light themes**, plus a background daemon on Linux and Windows (`--daemon`: a systemd user service on Linux, a per-user background process started by the GUI on Windows; `--headless` remains a compatibility alias).

## Platform support

| Feature | Windows | Linux |
| --- | --- | --- |
| Proxy engine (mixed entry, failover, health checks) | ✅ | ✅ |
| GUI | ✅ | ✅ (Wayland / X11) |
| Tray icon | ✅ | ✅ (KSNI/D-Bus, requires a tray host such as waybar) |
| System proxy takeover | WinINet registry with snapshot/restore/conflict protection | Writes `~/.config/environment.d/proxyone.conf` and refreshes the systemd user environment on the spot; newly launched desktop/service apps pick it up on restart, removed on switch-off |
| Run at login | HKCU Run registry key | XDG autostart `~/.config/autostart/proxyone.desktop` (sway needs `dex -a` in-session) |
| Auto-update | ✅ | ✅ (atomic rename replacement on Linux; TUN file capability is re-granted after replacement) |
| TUN mode | ✅ (run the background service as administrator; IPv4 TCP/DNS/UDP transparent capture; see below) | ✅ (IPv4 TCP/DNS/UDP transparent capture; requires `cap_net_admin`, and `cap_net_raw` is also granted by the installer; see below) |
| Background daemon | ✅ Per-user background process `proxyone --daemon` (named-pipe IPC, started automatically by the GUI; proxying continues after the GUI exits) | ✅ Split `proxyone --daemon` + desktop GUI, managed by `proxyone.service` |
| Headless mode | ✅ (`--daemon`; `--headless` is a compatibility alias) | ✅ (`--daemon`; `--headless` is a compatibility alias) |
| Chrome extension (support host installed by the install script) | ✅ (`install.ps1`) | ✅ (`install.sh`; popup status and switch controls) |

## Quick start

### Download or build

**Option 1 — install script (recommended on Linux)**

```bash
curl -fsSL https://raw.githubusercontent.com/zhuchentong/proxy-one/main/install.sh | bash
```

- Installs to `~/.local/bin/proxyone` by default; `--system` targets `/usr/local/bin`, `--prefix DIR` for a custom location. Run as a regular user (`--system` invokes sudo internally as needed; do not run the whole script with `sudo`).
- Also writes a desktop entry (`~/.local/share/applications/proxyone.desktop`), so `proxyone` is searchable in app launchers (KRunner / rofi / wofi, e.g. via Alt+Space) right after install.
- When a systemd user instance is available, the installer generates and enables `~/.config/systemd/user/proxyone.service` (`--no-service` skips it), so `proxyone --daemon` runs at boot under the user manager without a desktop session; if `Linger` is off the script prints `loginctl enable-linger`. Upgrades preserve a service the user disabled/masked; if a legacy `proxyone-headless.service` is detected it prints migration steps instead of stopping it or restarting the service.
- Also installs the Chrome extension support host `proxyone-nmh` and writes the per-user Chrome Host manifest by default (`--no-browser` skips it; Beta / Dev channel directories are supported).
- Attempts `setcap cap_net_admin,cap_net_raw+eip` for TUN mode (`--no-setcap` skips; failures print the manual command) and `proxyone --check-tun-cap` checks it. TUN authorization is performed from the desktop GUI and restarts the daemon.
- Downloads the latest GitHub release with sha256 verification; honors the `https_proxy` environment variable — set a proxy and retry if the network is restricted.
- Re-running the script performs an overwrite upgrade: the binary is written to a temp file in the same directory and atomically renamed (running processes keep the old inode), and systemd restarts the daemon with the new version. A running GUI is not killed; the installer reminds you to quit and reopen it. With `--no-service`, if the old service is still active the script reminds you to run `systemctl --user restart proxyone.service`.
- Requires a recent distro (glibc ≥ 2.35, OpenSSL 3); missing shared libraries are detected after install with a warning.
- Uninstall: `./install.sh --uninstall` (add `--system` for a system-level install; `--purge` also removes user data directories). It removes the installed binary, desktop entry, systemd unit and Chrome Host manifests from the install record while keeping the config database/logs by default; the record lives at `~/.local/state/proxyone/install-record` (`/usr/local/share/proxyone/install-record` for system-level installs).

**Option 1 (Windows) — one-line install (PowerShell 7+ only, per-user, no administrator rights)**

If PowerShell 7 is not installed yet, run this once and reopen your terminal:

```powershell
winget install --id Microsoft.PowerShell --source winget
```

Direct GitHub:

```powershell
iwr https://github.com/zhuchentong/proxy-one/releases/latest/download/install.ps1 -OutFile "$env:TEMP\proxyone-install.ps1"; pwsh -NoProfile -ExecutionPolicy Bypass -File "$env:TEMP\proxyone-install.ps1"
```

For networks in mainland China, use a mirror (replace the example domain; prefer a local proxy or a trusted mirror):

```powershell
iwr https://gh-proxy.org/https://github.com/zhuchentong/proxy-one/releases/latest/download/install.ps1 -OutFile "$env:TEMP\proxyone-install.ps1"; pwsh -NoProfile -ExecutionPolicy Bypass -File "$env:TEMP\proxyone-install.ps1" -Mirror https://gh-proxy.org/
```

> Third-party mirrors can disappear or tamper with the install script and downloaded executables; sha256 cannot defend against a malicious mirror. For a local proxy, set `$env:HTTPS_PROXY='http://127.0.0.1:7890'` first and then run the direct command.

Installs to `%LOCALAPPDATA%\Programs\proxyone` and launches the GUI by default; see `pwsh -File install.ps1 -Help` for custom directories, mirrors/proxies, autostart and uninstall (`-Uninstall` / `-Purge`).

**Option 2 — manual download**

Download `proxyone.exe` from [Releases](https://github.com/zhuchentong/proxy-one/releases) (Linux: `proxyone-linux-x64`; Windows TUN mode also needs `wintun.dll` next to it) and run it (double-click on Windows).

**Option 3 — build from source**

```bash
cargo build --release
```

> Building from source on Windows requires MSVC Build Tools and static CRT settings; see "Building & development → Windows build dependencies" below.

### Command-line arguments

| Argument | Description |
| --- | --- |
| (none) | Opens the GUI; proxying starts automatically |
| `--daemon` | Background daemon: owns the proxy engine, config, logs, system proxy, TUN and auto-update; on Linux managed by `proxyone.service`, on Windows started automatically by the GUI (one instance per user, no window) |
| `--headless` | Compatibility alias for `--daemon` |
| `--minimized` | Starts minimized to the tray (used by the login entry) |
| `--updated` | Internal: delayed start after an auto-update/manual restart, waiting for the old process to release locks and the listen port |
| `--check-tun-cap` | Checks whether the current binary/file has `cap_net_admin` (exit 0 if usable, otherwise 1 with grant hint); live daemon capability is shown in the GUI |
| `--export-config <file>` | Exports the current configuration as TOML text (read-only, the database is untouched); exit code 1 if there is no database yet |
| `--import-config <file>` | Imports configuration from TOML text (the database is backed up first); exit code 1 and nothing changes if the file is invalid |
| `--no-service` | `install.sh` option: skip systemd user service installation/enablement |
| `--uninstall` / `--purge` | `install.sh` options: uninstall recorded components (combine with `--system` for system-level installs); `--purge` is valid only with `--uninstall` and also removes user data directories (config database and logs) |
| `--no-browser` / `-NoBrowser` | `install.ps1` option: skip the Chrome extension support host (`proxyone-nmh`) and Chrome Host registration |
| `-Mirror PREFIX` / `-DownloadBase URL` / `-Proxy URL` | `install.ps1` options: explicit ghproxy-style mirror / full asset base URL / proxy; direct GitHub by default, no third-party mirror |
| `-PreferMirror` / `-NoMirror` / `-NoLaunch` | `install.ps1` options: explicitly enable the built-in public mirror list / disallow third-party mirrors / do not launch the GUI after install |
| `-DownloadOnly` | `install.ps1` option: download and verify into the cache directory (`%LOCALAPPDATA%\proxyone\downloads`) without stopping processes or installing. On the next install run, cached files that still match the published sha256 are not downloaded again; files in the install directory that are already up to date are neither overwritten nor cause running processes to be stopped |
| `-NoUac` | `install.ps1` option: do not request administrator rights when the background service runs elevated (as it does with TUN enabled); only print how to stop it manually and wait. By default the script shows one UAC prompt and ends the service itself once approved |

### Linux daemon / desktop GUI split

- **Background daemon**: `proxyone --daemon`, normally started at boot by the systemd user service `proxyone.service` (`Restart=on-failure`, `RuntimeDirectory=proxyone`), independent of Wayland/desktop sessions. It owns the 8888 engine, persisted config, logs, system-proxy sync, TUN runtime and auto-update.
- **Desktop GUI**: `proxyone` (started with `--minimized` from `~/.config/autostart/proxyone.desktop`) owns windows, tray and local drafts; it controls the daemon over a local Unix-socket JSON Lines IPC (`%t/proxyone/control.sock`, peer UID verified via `SO_PEERCRED`). Exiting or restarting the GUI does not interrupt proxying.
- **Single instance**: the GUI uses its own `proxyone-gui` lock and activation socket `%t/proxyone-gui.sock` (independent of the daemon `RuntimeDirectory`); launching again shows the existing window. If the daemon is unavailable, the GUI shows a visible "daemon not connected" page even with `--minimized`, with retry/start-service actions.
- **Tray semantics**: tray "Quit" exits only the GUI; the daemon keeps running. Use "Stop proxy service" to gracefully stop the daemon (restores system proxy/TUN routes and exits 0, so `Restart=on-failure` does not restart it).
- **Config & logs**: configuration lives in a SQLite database (`config.db`, see “Where the config lives”) and the daemon is its only writer; GUI saves carry `base_revision`, and a stale save surfaces a reload prompt. Logs sync by `log_epoch`; epoch resets on engine restart, log clear and daemon restart.
- **Dual-boot / WSL isolation**: Linux, Windows and WSL each install independently with their own binary directory, service hosting and config/data directories; they do not share binaries, services or Chrome Host manifests. Run the matching install script inside each environment.
- **Windows**: the same split, with a different host and transport —
  - `proxyone.exe --daemon` runs as a **per-user** background process (no window, no administrator rights), started by the desktop GUI on launch (the install script launches the GUI by default after installation; `-Autostart` writes the login entry; the daemon itself is not hosted by a scheduled task or service). No Windows service: the system proxy, autostart entry and config database are all per-user (HKCU / `%LOCALAPPDATA%`), which a LocalSystem service cannot manage.
  - Control channel: named pipe `\\.\pipe\proxyone-<user SID>` with a DACL granting only the current user and remote clients rejected; overlapped I/O allows concurrent read/write and write timeouts.
  - The single-instance lock is per user (`Global\proxyone-<SID>`).
  - GUI activation channel `\\.\pipe\proxyone-gui-<SID>`: a second launch only raises the existing window; tray "Quit" closes just the GUI.
  - Updates: the daemon restarts itself with `--updated --daemon` (no systemd); `--headless` equals `--daemon`.

### Verify

```bash
curl -x http://127.0.0.1:8888 https://www.google.com
curl -x http://127.0.0.1:8888 http://www.google.com/generate_204
curl -x socks5h://127.0.0.1:8888 https://www.google.com
```

All three commands should succeed (`test_curl.bat` in the repository is a batch version of the same checks).

## Graphical interface

### Main window

Compact card layout, default window 440×700:

- **Status card**: running state, listen address, active upstream, cumulative forwarded traffic and live rate.
- **Upstream cards**: priority badge, inline name/address editing, type dropdown (auto/http/socks5), health state with latency coloring, highlight for the upstream in use; per-card traffic stats with live rate, reorder up/down, delete.
- **Temporarily disable an upstream**: the switch on the right of each card is saved and applied instantly — the listener stays up, the engine is not restarted, in-flight connections are untouched; new connections stop going through that upstream and it is no longer probed. With every upstream disabled the gateway behaves as if none were configured: connections that match no forwarding rule go direct (the status card and the tray say so). A rule that names a disabled upstream treats it as missing and falls back to the priority chain.
- **Test all**: probes every enabled upstream concurrently. Clicking gives an immediate notice and disables the button ("Testing…") while the cards show spinners; when done, the status card summarizes the outcome (N usable / M failed, naming the failures) and the same summary is written to the log. A failed probe no longer keeps the previous latency — the card shows "probe failed" instead. Upstreams skipped by the TUN loop guard are listed individually in the log.
- **Add upstream**: the "＋ Add" button expands a form with an optional top-priority placement.
- **Theme**: the "☀/🌙" button in the top bar toggles dark/light and persists immediately.
- Every modification takes effect via "Save & apply", which writes the config database. A change that only touches routing rules is applied live to the running engine (only connections whose routing result changed are dropped); anything else restarts a running engine with the new configuration. The upstream on/off switches and the inline rule toggles are the exception: they are saved and applied on their own, without "Save & apply".

### Logs & statistics

- **Log panel** (bottom of the main window): the last 200 colored log entries with collapse/expand, per-line selection copy, copy-all, and clear.
- **Log page**: opens from the "↗" button on the log card; full-page browsing with keyword search and per-level filters (INFO / OK / WARN / ERR toggles), a match counter, and copy that follows the active filter; "←" or `Esc` returns to the main view.
- **Statistics page**: opens via the "Stats" button in the main window; per-upstream summary of health state (status / latency / check counts), cumulative traffic and connections, and current rate & peak (sampled every second, peak keeps its timestamp), with a one-click "Reset stats".

### Tray icon

- Three-state icon: green dot = running, gray dot = stopped, red dot = port bind failure; the tooltip shows current state and listen address.
- **Left click**: show/hide the main window (hiding keeps the engine proxying in the background).
- **Right-click menu**: show window / engine running (checked = started) / system proxy (checked = takeover) / TUN mode (Linux / Windows, checked = enabled; mutually exclusive with system proxy) / test all upstreams / upstream status (health, latency, traffic per upstream, with separate marks for disabled and testing) / open config file / quit / stop proxy service (Linux, stops the background daemon only). Tray "Quit" exits only the GUI; background proxying continues.
- Closing the window with ✕ hides to the tray; use the tray menu's "Quit" to exit fully.

> The Linux tray uses KSNI (D-Bus StatusNotifierItem): left click shows/hides the main window, and the context menu is rendered by the tray host (waybar, KDE, etc.); tooltip presentation depends on the host. In minimal sessions without a tray host the app degrades to no tray with a log entry; proxying is unaffected.

> Windows 11: if the tray icon is hidden, enable it under taskbar settings, or set `HKCU\Control Panel\NotifyIconSettings\<id>\IsPromoted` to `1`.

### Settings page

Enter via the "⚙" button in the main window; "← Back" or `Esc` returns:

| Section | Contents |
| --- | --- |
| General | Listen address, dark theme, forwarding log, system proxy, run at login, auto update check, open log directory, open config directory |
| Health check | Check interval, per-probe timeout, consecutive fail/success thresholds, test URL |
| TUN mode (Linux / Windows) | TUN switch (mutually exclusive with system proxy), permission status and grant entry (Linux: `cap_net_admin,cap_net_raw` grant button and manual command hint; Windows: "Start background service as administrator (UAC)") |
| About & updates | Current version, check for updates, download progress, restart to finish update |

## Chrome extension

ProxyOne ships a Chrome extension that opens a compact popup from the browser toolbar (Linux and Windows desktop), primarily for quickly inspecting and editing the local proxy's forwarding rules without opening the desktop app:

- **Quick forwarding rule editing**: reads the active tab hostname when the toolbar icon is clicked via `activeTab` (falls back to manual input), shows the matched rule and effective path, and switches the current site to Direct / Proxy / CF optimization in one click. If the matched rule is for the same hostname it updates that rule; if a parent/wildcard/default rule matched it inserts a new rule for the current hostname at the top without touching broader rules.
- **Full rule management**: add, edit, delete, reorder, enable/disable and test rules in both the popup and the options page. Actions include Direct / Proxy / CF optimization with upstream, CF strategy, candidate IPs and probe path fields, plus hit count, last used time, last CF IP and last test result. Rule changes use the daemon's live update path and stay in sync with the desktop app.
- View the background service version, engine phase, listen address, system proxy / TUN switch state, and upstream health / latency (disabled, testing and "probe failed" states are marked explicitly).
- Start / stop the engine, test all upstreams (the button is disabled while a run is in progress and a usable/failed summary is shown when it ends), enable or disable individual upstreams, toggle the system proxy and TUN mode, clear logs, and start the background service in one click.
- Change the daemon control endpoint in the "Settings" tab (an absolute Linux Unix socket path; leave empty for the default), which is handy for connecting to an isolated test instance; the current endpoint can be viewed and copied in the desktop GUI under "Settings → General".
- Enable automatic split routing, adjust its auto-update interval, set custom HTTPS data sources, and inspect loaded data, last update time and errors in the "Settings" tab; site lookups show the matched source (manual rule / gfwlist / GeoSite / GeoIP, etc.).
- Clear guidance plus retry / start actions when the background service is not running, the support host is missing, or versions are incompatible.

**Requirements**: Linux or Windows desktop v0.4.0 or newer (including the support host `proxyone-nmh`; automatic split routing requires desktop and support host v0.5.0 or newer, and the entry is hidden automatically on older versions). The extension talks to the local background service through the native messaging host `com.zhuchentong.proxyone`. It requests only `nativeMessaging` and `activeTab` permissions, does not control the browser proxy, does not access web content, and collects no data (see [privacy policy](docs/privacy-policy.md)).

**Install**

1. Run the install script:
   - **Windows**: `install.ps1` installs `proxyone-nmh.exe` into the install directory and writes the registry key `HKCU\Software\Google\Chrome\NativeMessagingHosts\com.zhuchentong.proxyone` (default value → `com.zhuchentong.proxyone.json` in the install directory; `-NoBrowser` skips it). On Windows Chrome locates user-level hosts through this registry key; `HKCU\Software` is shared by the 32- and 64-bit views, and no administrator rights are needed.
   - **Linux**: `install.sh` installs the support host `proxyone-nmh` and writes the Chrome Host manifest (default `~/.config/google-chrome/NativeMessagingHosts/com.zhuchentong.proxyone.json`; `--no-browser` skips this). If `google-chrome` does not exist but `google-chrome-beta` / `google-chrome-unstable` do, the manifest is written for every existing channel directory; relative `--prefix` paths still produce an absolute `path` in the manifest.
2. Once published on the Chrome Web Store, search for ProxyOne and install it directly. Before release, load it in developer mode:

   ```bash
   cd extension
   pnpm install
   pnpm build
   ```

   Open `chrome://extensions`, enable Developer mode, click "Load unpacked", and select `extension/.output/chrome-mv3`. The extension ID should be `hjdlajoblilabnkgmlfhddnnifnkknfa` (determined by `manifest.key` in `extension/wxt.config.ts`, matching the public key from the developer dashboard).

**Quick forwarding rule editing**

The top of the popup is a rules panel: it shows the active tab hostname and matched rule, with one-click Direct / Proxy / CF optimization buttons; you can also query any hostname or click "Add condition / Edit matched rule". The rule list supports enable/disable, move up/down, edit, delete and per-rule test (requires the engine to be running). "All rules" opens the full options page with search/filter and an arbitrary `host[:port]` lookup tester.

When the desktop app and extension edit rules at the same time, the daemon rejects stale writes by config revision: the extension shows a conflict notice, refreshes the rules and keeps your form values for confirmation/retry. CF optimization rules use the pool configured on the desktop "CF optimization" page and cannot use wildcard `*` hostnames.

**Custom control endpoint (advanced)**

The default endpoint is platform-specific: `$XDG_RUNTIME_DIR/proxyone/control.sock` on Linux and `\\.\pipe\proxyone-<user SID>` on Windows. To connect to an isolated test daemon, open the "Settings" tab in the popup or the rules management page, enter the absolute control endpoint (starting with `/` on Linux, `\\.\pipe\` on Windows) and save; save an empty value (or click "Restore default") to return to the default endpoint. Switching clears the old instance's state and logs before reconnecting; if the endpoint is unavailable the popup shows "Background service is not running" and the setting can be changed or reset at any time. The desktop GUI under "Settings → General" displays the current control endpoint with a "Copy" button. This setting requires the updated support host (v0.4.0+); older hosts hide the entry automatically.

**Troubleshooting**

- **"Desktop support host not found"**: re-run the install script without skipping browser support, and verify `proxyone-nmh` (`proxyone-nmh.exe` on Windows) exists in the install directory and the Chrome Host manifest / registry key was written.
- **"Background service is not running"**: run `systemctl --user start proxyone.service`, or click "Start background service" in the popup and retry.
- **Still unavailable after a desktop update**: in-app auto-update does **not** update the support host (`proxyone-nmh`) or the Chrome Host manifest / registry key. After a major desktop update, re-run the install script. The extension itself updates automatically via the Chrome Web Store.
- **Custom Chrome user data directory**: configurations using `--user-data-dir` or `CHROME_USER_DATA_DIR` do not read the per-user manifest; manually place `com.zhuchentong.proxyone.json` under `NativeMessagingHosts/` in that user data directory (or a system-level directory).

## System proxy

Both the settings page and the tray menu offer the switch; the state persists across restarts. The mechanism differs per platform (see [Platform support](#platform-support)): on Windows it takes effect immediately; on Linux the snippet is written and the systemd user environment is refreshed right away (`daemon-reload`), so desktop/service apps started afterwards pick it up on restart; apps launched from a terminal inherit the login shell environment and need a re-login; already-running programs are unaffected.

- **Enable**: points the WinINet system proxy (`Internet Settings` registry key) at the listen address and broadcasts the refresh, so running programs pick it up immediately; the previous values (ProxyEnable / ProxyServer / ProxyOverride / AutoConfigURL) are snapshotted to the data directory.
- **Bypass list is appended, never overwritten**: `localhost;127.*;<local>` is added automatically; user entries are preserved verbatim.
- **Disable / exit**: restores the snapshotted original values rather than blanking them; any other proxy previously configured (e.g. 8890) is restored as-is.
- **Crash self-healing**: a system proxy left pointing at this gateway by an abnormal exit is automatically restored on the next start; if the switch was on, the engine re-takes-over after starting.
- **Conflict protection**: takeover is surrendered only when "already taken over (snapshot exists) and changed by another program mid-session", avoiding write races with the other tool.
- The switch turns itself off when the engine stops, and re-takes-over when the engine resumes.

## TUN mode

TUN mode transparently captures all local IPv4 traffic (TCP and DNS) through a virtual interface without configuring each app; UDP inside TUN is forwarded via the engine's SOCKS5 UDP ASSOCIATE (direct egress bypasses TUN via per-platform marking / interface binding; SOCKS5 upstreams are cascaded over UDP ASSOCIATE; HTTP upstreams are skipped; on by default, set `[tun].udp_enabled = false` to fall back to the old behavior). It is **off by default**. It is mutually exclusive with the system proxy: enabling one turns the other off (also enforced when loading config).

- **Switch**: dedicated "TUN mode" page or the tray menu's "TUN mode" item; toggling restarts the engine. The daemon follows `[tun].enabled` from persisted config. The same page also edits the session limit, TCP/UDP idle timeouts, and the "bypass TUN addresses" list (IPv4 single addresses `/32` only; bare IPs are normalized and duplicates removed on save).
- **Bypass addresses**: `[tun].bypass_cidrs` accepts IPv4 host addresses only and stores them as `IP/32`. An existing `/32` already routed via the original gateway is reused and left in place; a conflicting route via another interface or next hop is never overwritten. Only routes newly installed by ProxyOne are removed when TUN stops.
- **Permission**:
  - **Linux (`cap_net_admin,cap_net_raw`)**: `cap_net_admin` is required to create the TUN device and install routes/nftables rules; `cap_net_raw` enables the raw-socket fallback for direct ICMP forwarding. Either `install.sh` runs `setcap cap_net_admin,cap_net_raw+eip <binary>` automatically, or the TUN mode page's "Grant TUN permission" button in the desktop GUI calls `grant_tun_cap_at()` (tries cached passwordless `sudo -n`, graphical `pkexec`, then prints the manual command) and restarts the daemon so the new file capability takes effect. `proxyone --check-tun-cap` checks the current process/file (exit 0 if usable; exit 1 with a hint otherwise); the live daemon capability is reported in the GUI. If the file has the capability but the running process does not, `systemctl --user restart proxyone.service` is required. Auto-update re-grants the file capability on Linux when the old binary had it (failure does not block the update and surfaces a GUI hint).
  - **Windows (administrator token)**: the TUN data plane runs inside the background daemon (wintun); creating the adapter and installing routes require administrator rights. Use "Start background service as administrator (UAC)" in the TUN mode page, then enable TUN. Without elevation, the page shows a permission hint and the tray switch brings the window forward with the failure reason.
- **Environment**: Linux requires `/dev/net/tun` (otherwise enabling fails with a `modprobe tun` hint); Windows requires `wintun.dll` (`install.ps1` downloads it from the release next to the executable; you can also place it next to the executable or in `System32`). Warnings are logged when systemd-resolved stub (`127.0.0.53`) or a global IPv6 default route is detected. Only IPv4 is captured (no IPv6 data plane yet); UDP inside TUN supports unfragmented IPv4 datagrams only (`FRAG≠0` dropped; destination port 53 is handled by the virtual DNS).
- **Loopback upstream exemption**: the local upstream's own outbound must bypass TUN, otherwise traffic loops:
  - **Linux**: the engine identifies the process listening on each loopback upstream address and installs nftables rules in table `inet proxyone_tun` (chain `output`): root upstreams are exempted by `meta skuid 0`; same-user upstreams by exact cgroup v2 path (`socket cgroupv2 level N`); unrecognized/other-user upstreams (and same-user upstreams with filecap/setuid) are rejected at enable time. Upstreams not yet listening are not forwarded to until exempted (added automatically within ~2s once listening); rules refresh automatically when the upstream restarts.
  - **Windows**: two layers that together match the Linux per-process exemption. (1) Per-flow interception: a TUN-captured flow that originates from an upstream process (resolved through the system TCP table: remote endpoint = the flow's destination, owner = the PID listening on the loopback upstream port) is dialed direct through the physical interface, and a `/32` bypass route is installed for that destination immediately so later connections bypass the TUN in the kernel. (2) Periodic sniffing: `GetExtendedTcpTable` (listening port → owning PID → ESTABLISHED remote IP) pre-exempts online nodes, plus system DNS. The destination set only grows during a session (cap 512); upstreams that are not running (port not listening) are not forwarded to. Addresses inside the fake-IP pool are never exempted (they can only be handled by the TUN's virtual DNS and data plane), and leftover `/32` bypass routes that send fake-IP pool addresses through the original gateway are purged whenever TUN is enabled or disabled. Known gaps: flows arriving as domain names, and upstream clients that dial out from a separate process, cannot be identified per process and fall back to the repeat-rate alarm and loop watchdog. Per-flow interception covers TCP only; UDP sent by the upstream process itself is not covered (see Known boundaries below).
- **DNS takeover**: on Linux port 53 is captured by the TUN route and answered by tun2proxy virtual DNS with fake-IPs; on Windows only the TUN adapter's own DNS is set to `198.18.0.1` (physical adapters stay untouched), with DNS cache flush on start/stop and automatic restore when the adapter is destroyed. A fake-IP stays mapped to its domain for 10 minutes, so an app's cached answer or retry still restores the domain; a connection that arrives as a literal fake-IP with no mapping left is rejected immediately (neither dialed direct nor handed to an upstream), so the app re-resolves.
- **Enable gate**: baseline probe through the engine entry, then enable TUN and run a 5-second self-check (fake-IP DNS + HTTP through TUN). If the post-enable check fails while baseline worked, TUN is rolled back automatically; if the baseline itself is down, TUN is kept with a warning.
- **Loop watchdog**: a loop-specific signal — the same `host:port` requested ≥30 times within 1 second — latched for 15 seconds while all upstreams are Down triggers automatic TUN shutdown and direct-connect recovery; no auto-retry. Scattered bursts during an upstream restart do not trigger it.
- **Data-plane exit watch**: if the data plane dies while TUN is running (adapter reset by the system, packet read failure, …), the split routes and DNS takeover would stay up with nothing forwarding — a machine-wide black hole — so the engine immediately disables TUN and restores the routes, logging the reason; no auto-retry. The enable sequence is covered too: a 3-second settle window follows data-plane start, and an exit inside it (a newly rebuilt adapter being reconfigured by PnP, seen occasionally on Windows) is rolled back and the adapter rebuilt, up to 3 attempts.
- **Fail-open**: `SIGTERM` cleans up the device, split routes and platform state (Linux fwmark rules and nft table; Windows adapter DNS and exemptions); after `kill -9` split routes are bound to the TUN device / adapter LUID, so they disappear immediately with the device/handle and the system falls back to direct (stale Linux nft tables are cleaned on next start).

See the Chinese README for the `[tun]` configuration example. **Known boundaries**: no IPv6 data plane (IPv4 only); ICMP handles IPv4 Echo Request only (fake-IP/non-unicast targets get a local synthetic Echo Reply; on Linux with `tun.icmp_forward = true`, real unicast IPv4 may be forwarded directly with synthetic fallback; ICMP never goes through proxy rules; synthetic latency is not real RTT; ICMPv6 unsupported), UDP inside TUN does not support fragmented datagrams (`FRAG≠0` dropped) or destination port 53, HTTP upstreams do not participate in UDP forwarding, and CF rules fall back to the upstream priority chain over UDP; on Linux, chained local proxies (upstream forwards to another local process) leave the actual egress process unexempted and are rejected on enable; same-user upstreams with filecap/setuid cannot be inspected via `/proc/<pid>/fd` and are rejected; on Windows per-flow interception covers TCP only, so UDP sent by the upstream process to a destination that is not yet exempted (UDP-based nodes such as hysteria/tuic, or UDP targets the upstream dials direct by its own rules) is captured by TUN and handed back to the upstream in a loop until the UDP session table fills (1024), after which new UDP targets are dropped for about one idle timeout; multicast, broadcast and link-local targets are never forwarded; every failed request triggers a health-check round while the upstream is down (pre-existing behavior); no root daemon.

## Split routing (gfwlist + GeoData)

Disabled by default, so upgrading does not change existing routing. Enable it in the desktop app's "Split routing" tab, the Chrome extension's "Settings" tab, or via `[split_routing]` (`enabled = true`) in the config. When enabled, routing is resolved in first-match order:

1. **Manual rules** `routes` (highest priority; can override automatic rules).
2. Zero-upstream direct fallback (when no rule matches and no upstreams are configured).
3. **gfwlist**: matching proxy entries route through the upstream chain; `@@` exception entries route direct and take precedence over proxy entries within the gfwlist layer. Unsupported regex/path entries are ignored, counted and logged.
4. **GeoData**: hostnames matching GeoSite CN / `geolocation-cn` route direct; IP literals matching CN in `Country.mmdb` route direct; everything else (non-CN or undetermined) is proxied.
5. Default fallback to the upstream priority chain (global proxy); with no upstreams, the existing direct fallback still applies.

The first release does not perform GeoIP fallback after DNS resolution. Data files live in the `split/` subdirectory of the data directory (Linux `~/.local/share/proxyone/split/`, Windows `%LOCALAPPDATA%\proxyone\split\`), not in `config.db`:

- `gfwlist.txt`: the official raw gfwlist;
- `geosite.dat`, `Country.mmdb`: Clash/Mihomo-compatible distributions from MetaCubeX `meta-rules-dat`.

Data is downloaded in the background on first enablement or when files are missing, then updated automatically every `update_interval_hours` (1–720, default 24). Updates can also be triggered manually in the desktop app's "Split routing" page or the extension, or customized with HTTPS mirror URLs. Downloads are attempted through the gateway first with a direct fallback; files are checked for size (64 MiB limit) and format and replaced atomically, preserving old data and recording errors on failure. Missing or unparsable data skips that layer without affecting existing proxying. Data updates only affect new connections and never disconnect existing ones.

## Run at login

The settings-page switch, per user and without administrator rights:

- **Windows**: writes the registry Run key (`HKCU\...\Run\proxyone`).
- **Linux**: writes an XDG autostart desktop entry (`~/.config/autostart/proxyone.desktop`).
- **At login**: the app starts with `--minimized` and hidden, so the proxy is ready immediately.
- **Path self-healing**: if the executable moves or the app is renamed, the saved path is repaired on the next start (legacy-name leftovers are cleaned up and the autostart intent migrates automatically).
- **State follows the system**: the GUI reads the real state at every launch instead of trusting its memory.

> sway note: sway does not parse the XDG autostart directory itself; add `exec dex -a` to your sway config to start the desktop GUI. The background proxy is kept running independently by the systemd user service `proxyone.service` (`proxyone --daemon`).

## Auto-update

The "About & updates" card checks for, downloads, and applies updates manually; the "auto check" switch (on by default) silently checks at startup at most once every 24 hours.

- **Source**: GitHub Releases (repository taken from the `repository` field in `Cargo.toml`); only the latest release is used — pre-releases are never offered.
- **Rate-limit fallback**: the check goes through the GitHub API first. Unauthenticated calls are limited to 60 per hour per exit IP, which a shared proxy exit can exhaust (HTTP 403). In that case the latest version is read from the redirect target of the `releases/latest` page and the download URLs are derived from the version tag, so a rate limit no longer fails the check.
- **Download channel**: while the engine is running, downloads are routed through the gateway itself, inheriting upstream failover; it falls back to a direct connection on failure.
- **Integrity checks**: Content-Length, `sha256` checksum, and the executable header must all match before anything is written.
- **Atomic replacement**: on Windows it uses "a running exe can be renamed" to perform the swap `current exe → .old`, `.new → current name`; on Linux it is a rename-over. On Linux the daemon restores the system proxy, stops the engine/TUN, replaces the binary and exits with a dedicated non-zero code so `proxyone.service` (`Restart=on-failure`) starts the new binary; manual mode keeps the `--updated` handoff. The desktop GUI detects the daemon version/instance change and offers a one-click GUI restart while preserving unsaved drafts.
- **Rollback**: `.old` retains the previous version; if the exe directory is read-only or another error occurs, the update aborts with a message, and `.old` can be renamed back manually.
- Check/download failures are surfaced gently or silently; proxying is never affected.

## Configuration

The configuration lives in a SQLite database, `config.db`, which the background service reads and writes — it is no longer edited by hand. To inspect or change it in bulk, export it to TOML text and import it back with `proxyone --export-config <file>` / `proxyone --import-config <file>` (see “Import & export”). The TOML below is that import/export format; it is identical to the old `config.toml`.

### Example

```toml
[general]
listen = "127.0.0.1:8888"

[health]
interval_secs = 8        # check interval
timeout_secs = 4         # per-probe timeout
test_url = "http://www.google.com/generate_204"
fail_threshold = 2       # N consecutive failures → mark DOWN
success_threshold = 2    # N consecutive successes → recover (anti-flapping)

[update]
auto_check = true        # silent GitHub update check at startup (at most once per 24h)

[[upstreams]]
name = "fmclient"
addr = "127.0.0.1:8890"
type = "auto"            # auto | http | socks5
priority = 1             # lower value = higher priority
# username = "u"         # optional: upstream auth (SOCKS5 RFC 1929 / HTTP Basic)
# password = "p"
# enabled = true         # optional: false = temporarily disabled (kept in the config, excluded from routing and health checks; default is enabled)

[[upstreams]]
name = "clash"
addr = "127.0.0.1:7890"
type = "auto"
priority = 2

# Automatic split routing (disabled by default; also managed in the desktop "Split routing" page or the Chrome extension "Settings" tab)
[split_routing]
enabled = false
auto_update = true
update_interval_hours = 24   # 1–720
# Optional HTTPS mirror overrides; leave empty to use the built-in sources
# gfwlist_url = "https://..."
# country_mmdb_url = "https://..."
# geosite_url = "https://..."
```

### Where the config lives

- The database is a single file, `config.db` (SQLite is built into the binary, no system library needed; the file is readable and writable by its owner only).
- **Search order**: the exe's directory (portable mode) → the user config directory → the data directory → the working directory; if none exists, one is created in the user config directory (the data directory on Windows).
- A `config.db` next to the exe always wins, making portable use easy; it still works when the exe sits in a read-only directory.
- **Upgrading from an older version**: on first start, if there is no `config.db` but an old `config.toml` is found, the database is created next to it and the old file's contents are imported. The `config.toml` is kept untouched and never read again (its permissions are tightened to owner-only), and the UI shows where the config was imported from. If the old file has a syntax error, the defaults are used and the UI suggests the import command.
- **Restart the background service and the UI after upgrading**: the install script restarts the background service automatically (if the service was disabled by the user it stays disabled and must be started manually; after a package upgrade run `systemctl --user restart proxyone.service`), then quit and reopen the UI. An older UI that was already running, or an older background service that has not been restarted, is limited to read-only (the UI says so) because the protocol versions differ, until it is restarted.
- **Downgrading to an older version**: the older version still reads the retained `config.toml` and does not see changes made after the upgrade; run `--export-config` before downgrading and, if needed, overwrite the retained `config.toml` with it.
- **User config directory**: `%LOCALAPPDATA%\proxyone` on Windows, `$XDG_CONFIG_HOME/proxyone` (default `~/.config/proxyone`) on Linux.
- **Data directory** (state files, logs): the same path as the config directory on Windows, `$XDG_DATA_HOME/proxyone` (default `~/.local/share/proxyone`) on Linux.
- **Engine logs** go to `<data dir>/logs/proxyone.log`, rotating to `proxyone.log.1` past 5 MB; the settings page offers shortcuts to open the log and config directories.
- **Downgrade, then upgrade again**: if `config.toml` was edited while running an older version, upgrading only shows a hint — nothing is merged automatically; import the file by hand.
- **Damaged database**: if it cannot be opened, it is set aside as `config.db.corrupt.<timestamp>` and rebuilt by the rules above; the UI says so.

### Import & export

```bash
proxyone --export-config backup.toml     # read-only export of the current configuration (file is owner-only)
proxyone --import-config backup.toml     # import; the database is backed up first as config.db.bak-<timestamp>
```

- An import file with a syntax error or an invalid listen address is rejected and nothing changes.
- On Linux, a running background service performs the import itself and applies it like “Save & apply”; when it is not running, the command-line process writes the database directly (a running headless instance needs a restart to pick it up).
- On Windows, quit ProxyOne before importing.

### Upstream authentication

`username` / `password` are optional; leave them empty for no auth:

- **SOCKS5 upstreams**: the RFC 1929 username/password subnegotiation is performed; the greeting offers both `0x02` (preferred) and `0x00` (fallback) methods, so either server choice works.
- **HTTP upstreams**: CONNECT tunnels and plain-HTTP forwarded requests automatically carry `Proxy-Authorization: Basic`; it is only added toward the HTTP-type upstream and never leaked to target sites.
- Failed authentication is treated as upstream failure: the upstream is marked DOWN and traffic switches to the next one.

## How it works

1. **Protocol detection**: with `type = "auto"`, a SOCKS5 handshake is sent to the upstream; a `0x05` response marks SOCKS5, anything else HTTP. Detection results are cached, or the type can be fixed manually.
2. **Active health checks**: every `interval_secs` a GET to `test_url` goes through each upstream (expecting 2xx) with latency recorded; `fail_threshold` consecutive failures mark DOWN, `success_threshold` consecutive successes recover UP; a round runs immediately at startup.
3. **Passive fast failover**: a failed dial on a new connection (refused / handshake error) marks the upstream DOWN immediately and switches in-place before any byte is forwarded, also triggering a full check round; a target-side failure discovered after the tunnel is established (non-2xx CONNECT, SOCKS5 error code) does not mark DOWN but still switches.
4. **Routing and switch-back**: every new connection picks the highest-priority UP upstream; recovered high-priority upstreams regain new connections automatically. If everything is DOWN, dialing still proceeds by priority.
5. **No connection migration**: switching affects new connections only; established connections keep their upstream until they end.

## Project layout

```text
Cargo.toml              Workspace root: the root package proxyone (the only binary crate) + members under crates/*; shared dependency versions live in [workspace.dependencies]
src/
  main.rs                Entry: CLI args (--daemon / --headless / --minimized / --updated / --check-tun-cap, --export-config / --import-config), single-instance lock, dispatch to daemon / headless / GUI
crates/                 Dependency direction: types <- protocol <- ipc and types <- store; core depends on types + store; daemon / client depend on core + protocol + ipc; gui depends on client + core + protocol
  proxyone-types/        Pure data models (serde only): config schema, observable engine state, directory conventions, version
    config.rs            Config schema, defaults, load-error type and candidate locations of the config file / database
    engine/state.rs      Snapshot, log entries, phase, health status, rule runtime state and timeline cells
    engine/cf.rs         Observable CF pool state: pool status, job stats/progress, candidate summary
    paths.rs             User data/config directories and XDG base-dir resolution
    version.rs           Single source of truth for the version (CURRENT_VERSION)
  proxyone-protocol/     Local IPC wire protocol (depends on types only): JSON Lines requests/responses/events, rule-level requests, RuntimeView, log epoch & timeline wire DTOs
  proxyone-store/        Config database (built-in SQLite; depends on types only): schema & versions, transactional reads/writes, revision conflicts, pending notices
  proxyone-ipc/          IPC client base: control socket path, the one-shot DirectClient (handshake + SO_PEERCRED same-user check), and the long-lived event Session
  proxyone-nmh/          Chrome native messaging host (Linux / Windows): reuses proxyone-ipc::Session, forwards state / logs / actions via a whitelist; never depends on core / client / GUI
  proxyone-core/         Backend core: config persistence, proxy engine, auto-update and system-side platform code
    store.rs             Database bootstrap: locate config.db, automatic migration from the old config.toml, notices, TOML import / export
    config.rs            Config sanitizing, rule normalization, backup file names and immediately-persisted fields
    update.rs            Auto-update: GitHub Releases check, gateway-first download, atomic replacement
    httpc.rs             Minimal HTTPS client (native-tls, CONNECT tunnel via the gateway)
    util.rs              Small utilities (human-readable byte formatting, listen address validation)
    headless.rs          Headless mode for non-Linux: in-process engine + graceful exit on Ctrl+C / SIGTERM
    platform/            Platform layer (system side): business code targets one API; platform details stay here
      mod.rs             Module switch: autostart / sysproxy / instance via #[cfg] + #[path] file pairs
      desktop.rs         Desktop interop: open or reveal paths in the file manager
      autostart_windows.rs  Run at login (Windows): HKCU Run registry + path self-healing & rename migration
      autostart_linux.rs    Run at login (Linux): XDG autostart desktop entry
      sysproxy_windows.rs   System proxy (Windows): WinINet registry + snapshot/crash-healing/conflict protection
      sysproxy_linux.rs     System proxy (Linux): environment.d snippet
      instance_windows.rs   Single-instance lock (Windows): named mutex Global\<name>-<user SID>
      daemon_launch_*.rs    Start the background daemon: Linux systemctl --user start; Windows windowless spawn of proxyone.exe --daemon
      instance_linux.rs     Single-instance lock (Linux): data_dir lock file + flock
      tun_auth_linux.rs / tun_auth_stub.rs  TUN capability (cap_net_admin,cap_net_raw) detection, on-demand grant and re-grant after update
      tun_embed.rs      Embedded tun2proxy data plane (TUN forwarding session lifecycle)
      tun_routes_linux.rs / tun_routes_spec.rs / tun_routes_stub.rs  TUN split-routing spec and Linux rtnetlink install/rollback
      tun_exempt.rs / tun_exempt_linux.rs  Loopback-upstream egress exemption: process/cgroup detection, nft rules and listener refresh
      tun_peers_windows.rs / tun_guard_windows.rs  Windows loopback-upstream egress: TCP-table sniffing and per-owner flow interception (TUN loop prevention)
      tun_conflict.rs   Pre-flight TUN check (whether another VPN/TUN already owns the default route)
      tun_env.rs        TUN environment probing and hints (/dev/net/tun, systemd-resolved, global IPv6)
    engine/              Proxy engine
      handle.rs          Engine lifecycle (background thread + tokio runtime, start/stop)
      state.rs           Shared runtime state: snapshot, 200-entry log ring, EngineCtx (data types live in proxyone-types)
      rates.rs           Traffic rate sampling: 1 s deltas over cumulative bytes → current rate & peak
      filelog.rs         Log persistence: append + 5 MB rotation
      server.rs          Inbound listener + first-byte protocol sniffing (0x05 SOCKS5 / HTTP / 0x04 rejected)
      http.rs            Inbound HTTP: CONNECT tunnels, absolute-URI rewrite, hop-by-hop stripping
      socks5.rs          Inbound SOCKS5: no-auth handshake + CONNECT
      router.rs          Upstream selection: priority-ordered pure fn + in-place per-connection failover
      egress.rs          Direct egress marking (SO_MARK to bypass TUN) and internal DNS resolution
      tun_gate.rs        TUN enable gate: baseline probe → 5 s self-check → rollback on failure
      tun_watch.rs       Loop watchdog: ≥30 hits/s on one target with every upstream Down → auto-disable TUN
      ruletest.rs        Single-rule connectivity test: dial via the rule's egress path, log the result
      health.rs          Health-check loop + hysteresis transitions (pure fns)
      cf.rs              CF optimized-IP pool for routing rules: collect/verify/throughput/persist/schedule + lazy revalidation
      upstream.rs        Upstream dial entry: protocol probe/cache + DialError classification
      upstream/
        dial_http.rs     HTTP CONNECT upstream dialing (with Basic auth)
        dial_socks5.rs   SOCKS5 upstream dialing (RFC 1929 username/password)
        mock.rs          Test-only mock upstream (compiled in test builds only)
      b64.rs             Standard padded Base64 (for auth headers)
      stream.rs          Tunnel stream utilities: PrefixedStream (prefix replay), read_head, CountingStream (live traffic accounting)
      url.rs             host:port / authority / probe-URL parsing
  proxyone-daemon/       Background daemon (lib.rs, Linux / Windows): config/engine/sysproxy/TUN/update, local control channel server (Unix socket / named pipe) & action worker; never depends on client / GUI
  proxyone-client/       Unified Backend API: RemoteBackend (IPC reconnect/event cache, Linux / Windows) & LocalBackend (in-process engine, non-Linux platforms)
    lib.rs              Backend abstraction, events and result types
    local.rs            In-process backend: owns the engine and the config database directly
    config_cmd.rs       Command-line import / export: delegated to a running daemon, otherwise reads/writes the database directly
    remote.rs           Daemon IPC client: long-lived connection, event subscription and reconnect; tray direct actions (tray_*_direct)
  proxyone-gui/          Desktop UI (egui/eframe): pages and interaction, tray, window show/hide and activation channel
    lib.rs              Public entry: run_gui_local / run_gui_remote and the activation channel
    runner.rs           GUI process entry: assembles window, theme, fonts and tray, then runs the event loop
    platform/           Platform layer (UI side)
      tray.rs           Tray: status icon / context menu (Windows native, Linux KSNI/D-Bus, incl. stop daemon)
      window_control.rs Main-window show/hide control
      gui_activation.rs Linux GUI single-instance activation socket (%t/proxyone-gui.sock, SO_PEERCRED)
    ui.rs               App state & eframe orchestration (logic: tray/close interception + layout)
    ui/
      update_flow.rs    Update UI orchestration: check/download threads & state machine
      cards.rs          Main view & cards: status / upstream / add / logs / footer
      nav.rs            Side navigation: page switching, theme toggle and SVG vector icons
      logs.rs           Dedicated log page: keyword & level filters, match count, filtered copy
      stats.rs          Dedicated statistics page: per-upstream health, traffic, rate & peak
      settings.rs       Settings page: general / health check / about & updates
      rules.rs          Dedicated routing-rules page: tri-state rule editing, per-rule test & CF pool summary
      cf_pool.rs        Dedicated CF pool page: pool on/off, strategy, refresh status and candidates
      dialogs.rs        Global overlays: toast, config-repair details, overwrite and close confirmations
      window_state.rs   Window size persistence: window.json (debounced writes)
      theme.rs          Dark/light palettes, Visuals tuning, CJK font loading
      widgets.rs        Basic widgets: cards, pill badges, toggle switch, buttons, log coloring
      style_guard_tests.rs  Style-guard test: pages must not bypass theme tokens with raw colors/sizes/radii/spacing
extension/              Chrome extension (WXT + Vue 3 + TypeScript): popup panel, Chrome native messaging client, Vitest tests and store assets
tests/
  test_install.sh         install.sh behaviour tests (isolated HOME/XDG; never touches real user dirs)
  test_dep_boundaries.sh  Crate layering gate: asserts dependency direction via cargo tree (also run in CI)
```

## Building & development

```bash
cargo build --release
```

The artifact is a self-contained single file `target/release/proxyone` (`proxyone.exe` on Windows; TUN mode additionally needs `wintun.dll` next to the executable or in `System32`, provided by the release and `install.ps1`). Unit tests: `cargo test --workspace` (covering config parsing, version comparison, GitHub asset filtering, sha256 parsing, URL/authority parsing, HTTP rewrite semantics, router candidate ordering, health-check hysteresis, header reader, etc., plus platform-specific cases).

> The workspace's default member is only the root package: without `--workspace`, `cargo test` / `cargo clippy` cover just the root crate (which has no tests of its own), so always pass `--workspace` in this repository. Before submitting, run `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` (`--all-targets` covers examples / benches, matching the CI gate). Crate layering gate: `bash tests/test_dep_boundaries.sh`.

> The Rust toolchain version is pinned by the repository-root `rust-toolchain.toml` (currently 1.101.0, matching CI); `rustup` will automatically install and switch to it when you enter the repo. When upgrading the toolchain, update both `rust-toolchain.toml` and `.github/workflows/ci.yml`.

### Windows build dependencies

Install the Rust toolchain (`rustup` switches to 1.101.0 automatically via `rust-toolchain.toml`) and Visual Studio Build Tools with the "Desktop development with C++" workload (provides the MSVC linker and a C compiler; `rusqlite`'s bundled SQLite needs a C compiler). Release builds use the static CRT and do not depend on `VCRUNTIME140.dll`; to reproduce locally:

```powershell
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = '-C target-feature=+crt-static'
cargo build --release
```

### Linux build dependencies (Manjaro / Arch)

```bash
sudo pacman -S --needed rust gtk3 openssl pkgconf
cargo build --release
```

The GUI requires a Wayland or X11 session; `noto-fonts-cjk` is recommended for CJK text. On Debian/Ubuntu the equivalent packages are `libgtk-3-dev`, `pkg-config`, `libssl-dev`.

### Chrome extension build

Requires Node.js ≥ 22 and pnpm:

```bash
cd extension
pnpm install
pnpm exec wxt prepare
pnpm compile      # vue-tsc type check
pnpm test         # Vitest unit tests
pnpm build        # outputs .output/chrome-mv3
pnpm zip          # outputs .output/proxyone-extension-<version>-chrome.zip
```

### Development notes

- The GUI renders with **wgpu** (DX12/Vulkan, remote-desktop friendly); the glow (OpenGL) backend was verified to produce blank windows — not only in remote sessions but also locally on NVIDIA drivers (re-confirmed and reverted in 2026-09); do not switch back.
- Windows release builds use the MSVC toolchain (`x86_64-pc-windows-msvc`) with the static CRT (CI sets `CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS=-C target-feature=+crt-static`), so releases do not depend on `VCRUNTIME140.dll`; this repository has no directory-level `rustup override`.
- The repository does not contain a `.cargo/config.toml` (`/.cargo/` is ignored by `.gitignore`); personal settings such as crates mirrors must be created locally and do not affect the default repository build.

## Known limitations

**Proxying semantics**

- No UDP proxying (SOCKS5 supports CONNECT only; BIND / UDP ASSOCIATE are explicitly rejected)
- Inbound SOCKS5 supports no-auth only (the listener binds loopback only, so local use needs no auth); SOCKS4 requests are rejected
- Plain-HTTP forwarding forces `Connection: close` (one connection per request; browsers and WebSocket are unaffected — ws goes through CONNECT)
- Health-check `test_url` supports `http://` only (the default generate_204 is http)

**Platform & deployment**

- The Linux tray requires an SNI tray host in the session (waybar tray module, KDE, etc.); without one it degrades to no tray
- Linux system proxy is an environment.d snippet (newly launched desktop/service apps pick it up on restart; terminal apps need a re-login); no live takeover of running programs
- The default 8-second health checks amount to ~10k generate_204 probes per upstream per day — harmless by design; adjust the interval in the GUI if desired
- TUN mode is IPv4-only on both Linux and Windows. On Linux, chained local proxy upstreams or same-user upstreams with filecap/setuid cannot be exempted and are rejected at enable time; it requires `cap_net_admin` (with `cap_net_raw` for the ICMP raw-socket fallback; both re-granted after update, manual grant as fallback), and no root daemon is provided. On Windows, loopback-upstream exemption relies on per-flow interception plus TCP connection sniffing; the upstream process's own UDP outbound is outside interception (see Known boundaries). A WireGuard/VPN adapter that owns the default route conflicts with TUN preflight and is rejected. External VPN clients (such as WireGuard Tunnel) may rewrite their endpoint's `/32` route to point at TUN after ProxyOne enables it; static bypass routes are installed only at enable time and are not continuously reasserted while TUN is running, so this dynamic coexistence scenario is not yet guaranteed. After a hard kill on Windows, ProxyOne-installed bypass `/32` routes can remain as harmless direct routes until removed manually or rebooted (the exception is routes inside the fake-IP pool: those are always black holes and are purged automatically the next time TUN is enabled or disabled).
- Single-binary filecap boundary: in this first Linux release the GUI and daemon share one executable, so the file-level `cap_net_admin,cap_net_raw` is inherited by the GUI process too (trusted local code with no remote content); `cap_net_raw` supports the ICMP raw-socket fallback and widens the permission boundary; a dedicated GUI-less daemon binary can narrow this later
- Windows background service scope: a per-user background process started after login (by the GUI / the autostart entry); no Windows service (nothing runs before login). TUN runs inside that daemon and requires launching it as administrator via UAC. `proxyone.service` does not stop a legacy `proxyone-headless.service` automatically (follow the printed migration steps)
- Chrome extension: Linux / Windows desktop v0.4.0+ and the local background service only; the support host (`proxyone-nmh`) and Chrome Host manifest / registry key are not updated by in-app auto-update, so re-run the install script after desktop upgrades; custom Chrome user data directories require manually placing the manifest

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) at your option.
