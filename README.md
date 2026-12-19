# victus-ctl

[![CI](https://github.com/AlpSolak/victus-ctl/actions/workflows/ci.yml/badge.svg)](https://github.com/AlpSolak/victus-ctl/actions/workflows/ci.yml)

Ultra-lightweight, headless Rust replacement for **OMEN Gaming Hub (OGH)** on the **HP Victus 16-r1xxx** (`BaseBoard = 8C99`, Thermal Policy `V1`).

Built for clean Windows 10/11 (including Tiny11) installs **without installing OGH** and with **Secure Boot enabled**. Uses only the built-in HP BIOS WMI mailbox (`root\WMI\hpqBIntM`) plus the Microsoft-signed [PawnIO](https://github.com/namazso/PawnIO) driver for read-only CPU package temperature.

> **Disclaimer:** Use at your own risk. This project is **only verified on `8C99` (BIOS `F.15`, Thermal Policy `V1`)**. The daemon refuses to write on any other motherboard ID or thermal policy version.

---

## Features

- **Single tiny binary (`~1.3 MB`)** — zero GUI, zero Electron/WebView, zero unsigned EC/MSR/WinRing0 drivers.
- **Exact OGH Performance Profile (Thermal Policy `V1`):**
  - AC mode: `0x1A` Performance (`0x31`) → settle `500 ms` → `0x22` GPU Power (`cTGP=1, PPAB=1, D1, GPS=87°C`) → settle `50 ms` → `0x29` Smart Performance Gain (`+15 W` = `50 W` concurrent TDP) with `0x2A` verify-and-retry (`3×`) and periodic `120 s` drift self-healing (`v1.1.1`).
  - Battery (DC) mode: automatically switches to `Default (0x30)` + `PPAB=0` + `0 W` gain (`35 W` requested; firmware may clamp to `30 W` on DC).
  - **Maximum Battery Drain (`40%`):** pure software floor (`60%` battery threshold, `63%` release hysteresis) matching OGH's `AdaptivePowerControlV1` behavior.
  - **Chassis IR Overheat Protection:** step-threshold fan response (`>= 55°C → 3900 RPM`, release `<= 53°C`) paired with temporary PPAB disable (`0x22 [1,0,1,87]`).
- **Smooth Fan Curve Engine (`config.toml`):**
  - Arbitrary number of `(temp_c, level)` curve points with 100 RPM (`1 level`) piecewise-linear interpolation.
  - Asymmetric EWMA (`lambda_up = 0.25`, `lambda_down = 0.08`), `±1.5°C` hysteresis, slew-rate limiting (`+400 / -200 RPM` per tick).
  - Supports both **`coupled`** (`Fan2 = Fan1 + 3`, default, matches OGH `0x2F` table) and **`independent`** dual-fan modes (verified working on `8C99` firmware, guarded by `max_fan_delta = 10` which only raises the cooler fan).
  - Hard-blocks forbidden fan levels `1..=17` (`100..=1700 RPM`) and enforces absolute `8C99` hardware ceilings (`HW_MAX_FAN1_LEVEL = 58`, `HW_MAX_FAN2_LEVEL = 61`) in both `config.toml` validation and the final WMI layer.
  - Separate **25 s `0x10` keep-alive + `0x2E` refresh** prevents the HP EC failsafe timer from locking fans to 100% after 1–2 minutes.
- **Safety & Reliability (`v1.1.0` Hardened):**
  - **Independent, supervised 5 s Thermal Watchdog** (`src/watchdog.rs`) on its own COM thread: synchronous startup handshake (daemon will not start unprotected), runtime reconnect, bidirectional heartbeat monitoring (main loop drops to `SAFE_AUTO` if watchdog dies/stalls), startup no-sensor grace (`no_sensor_startup_grace_s = 20`), and bounded `wmi_lock` bypass so a hung main thread can never block emergency `Max Fan (0x27=1)`.
  - **Strictly typed sensors & explicit CPU Degraded Mode:** `cpu_package_c` (PawnIO), `gpu_c` (NVML), `chassis_ir_c` (`WMI 0x23[0]`), and `pch_c` (`WMI 0x23[2]`) are never conflated. If PawnIO is absent or blocked, `victus-ctl` enters explicit CPU Degraded Mode (`degraded_cpu_behavior = "safe_floor"` with `2800 RPM` floor + GPU/IR curves, or `"bios_auto"`) and retries PawnIO automatically.
  - **Configurable BIOS compatibility policy (`bios_policy`):** evaluates `(board_id, thermal_policy == 1, bios_version)` against `verified_bios_versions = ["F.15"]`. Defaults to `"warn_and_verify"` (Event Log warning + strict `rwReturnCode` checks); set `"strict"` to block all WMI writes on unverified BIOS versions until validated with `probe`.
  - Native **Windows Service** (`New-Service`, `LocalSystem`, `Winmgmt` dependency, `STOP`/`SHUTDOWN`/`PRESHUTDOWN`/`POWEREVENT`, `2 MB` log rotation, `sc failure` auto-restart).
  - Safe exit fan parking (`safe_exit_park_level = 26`) before handing control back to BIOS Auto (covers HP EC's ~120 s manual handover window).
  - **BIOS Update Guard:** compares `Win32_BIOS.SMBIOSBIOSVersion` against `state.json`, warns via Windows Event Log (`Event ID 2001`), and switches to safe BIOS Auto on consecutive WMI errors.
- **Isolated BIOS Undervolt Recovery (`0x37`):**
  - **Never** called by the normal daemon or Windows Service loop.
  - Defaults to `--dry-run`; only writes when explicitly invoked with `--confirm-bios-write` (range guarded `-250..=0 mV`, pre/post `0x36` readback).

---

## Verified Hardware

| Component | Value |
|---|---|
| Laptop | HP Victus 16-r1049nt (`16-r1xxx`) |
| BaseBoard (`Product` / `Version`) | `8C99` / `10.33` |
| BIOS | Insyde `F.15` (Thermal Policy `V1`) |
| CPU | Intel Core i5-14500HX |
| GPU | NVIDIA GeForce RTX 4060 Laptop GPU (`NVML`) |
| Fan Range (`0x2F`, 42 entries) | `0` (off), `18/21` (`1800/2100 RPM`) → `58/61` (`5800/6100 RPM`) |
| Concurrent TDP (`0x28` / `0x2A`) | Base `35 W`, Max `+15 W` = `50 W` |
| BIOS Undervolt (`0x36 ID=3`) | `-165 mV` (`min=0, max=+500 mV`, single combined rail) |

> **RAM Note:** `victus-ctl.exe` itself is `~1.3 MB`. Runtime memory is `~35 MB WS / ~23 MB Private` (zero leaks across 5-minute load tests); ~25 MB comes from NVIDIA's loaded `nvml.dll`.

---

## Quick Start (Pre-Built Release)

1. Install **Microsoft-signed PawnIO `v2.1.0+`** (recommended for accurate CPU package die temperature):
   ```powershell
   winget install --id namazso.PawnIO -e
   ```
   Ensure your NVIDIA driver is installed (for `nvml.dll`).
2. Download and extract `victus-ctl-v1.1.1-win64.zip` from [Releases](../../releases).
3. Open **Administrator PowerShell** in the extracted folder (or in `scripts\` of a git clone after `cargo build --release`) and install as a Windows Service:
   ```powershell
   powershell -ExecutionPolicy Bypass -File .\install-service.ps1
   ```
   *(Do **not** run simultaneously with OMEN Gaming Hub / `HPOmenCap`.)*

### Uninstall
```powershell
powershell -ExecutionPolicy Bypass -File .\uninstall-service.ps1
```
*(Add `-PurgeFiles` to remove `config.toml` and `state.json` too.)*

### Emergency Recovery
Right-click **`restore-auto.cmd`** → **Run as administrator** to immediately stop the service and return fans to BIOS Auto with safe parking.

---

## CLI Reference

```text
victus-ctl probe [--watch] [--json]        # Read-only hardware, WMI, sensor & undervolt check
victus-ctl run [--duration-secs 0]         # Run foreground daemon (Ctrl+C exits safely)
victus-ctl service                         # Windows Service Control Manager (SCM) entrypoint
victus-ctl set-mode <performance|default|cool> [--bios-fan-auto]
victus-ctl set-gpu-power [--preset max|balanced]
victus-ctl set-power-gain <0..15>          # 0x29 + 0x2A readback verification
victus-ctl set-battery-drain <10..40>      # Software floor preview (no WMI write)
victus-ctl set-fan <fan1> [fan2]           # 0 or 18..58 (1..17 strictly blocked)
victus-ctl restore-auto [--mode performance]
victus-ctl undervolt [--offset-mv -165] [--confirm-bios-write]  # Dry-run by default!
```

---

## Building From Source

Requires Rust (`stable-x86_64-pc-windows-gnu` or `stable-x86_64-pc-windows-msvc`):

```powershell
cargo test
cargo build --release
```

The standalone executable is written to `target\release\victus-ctl.exe`.

---

## Documentation

- [`docs/PROTOCOL_8C99.md`](docs/PROTOCOL_8C99.md) — Verified WMI `root\WMI\hpqBIntM` opcodes, byte layouts, and hardware measurements.
- [`docs/DECISION.md`](docs/DECISION.md) — Comparison with `P4R1H/Ohman` and `theantipopau/omencore`.

---

## Türkçe Özet

**victus-ctl**, HP Victus 16-r1049nt (`8C99`, BIOS `F.15`, Thermal Policy `V1`) için **OMEN Gaming Hub (OGH) kurmadan** çalışan, sıfır arayüzlü (`~1.3 MB`), Secure Boot uyumlu bir Rust arka plan servisidir. `Performance (0x31)`, `Smart Performance Gain (+15 W = 50 W)`, `Maximum Battery Drain (%40 / %60 taban)`, esnek noktalı yumuşak fan eğrisi (`coupled` varsayılan veya `max_fan_delta=10` korumalı `independent`), `25 sn` `0x10` keep-alive, `5 sn / 95°C` bağımsız Thermal Watchdog, AC ↔ DC geçişi, uyku/uyanma desteği ve yalnızca `--confirm-bios-write` ile çalışan izole BIOS undervolt kurtarma (`0x37`) özelliklerini içerir.

> **Uyarı:** Yalnızca `8C99` anakart üzerinde canlı doğrulanmıştır. Farklı anakartlarda yazma komutları güvenlik gereği otomatik engellenir. Kullanım sorumluluğu kullanıcıya aittir.

---

## Credits & License

- Research cross-referenced against [P4R1H/Ohman](https://github.com/P4R1H/Ohman) and [theantipopau/omencore](https://github.com/theantipopau/omencore).
- CPU MSR read-only temperature powered by [PawnIO](https://github.com/namazso/PawnIO) (`assets/IntelMSR.bin`, LGPL-2.1 — see [`assets/PAWNIO_MODULES_COPYING`](assets/PAWNIO_MODULES_COPYING)).
- `victus-ctl` itself is licensed under the [MIT License](LICENSE).
