# DECISION — Ready-Made OSS vs. Custom `victus-ctl`

> **Sources Audited:**
> - `P4R1H/Ohman` (`https://github.com/P4R1H/Ohman`, commit `811078c9bc6da0bfe1b9a5557e73d4dbfe9d27d3`)
> - `theantipopau/omencore` (`https://github.com/theantipopau/omencore`, commit `a86ec0213b1f57f20603b9421df26257b1187099`)
> - Live hardware measurements on **HP Victus 16-r1049nt (`8C99`, BIOS `F.15`)** — see [`PROTOCOL_8C99.md`](PROTOCOL_8C99.md)

---

## 1. Decision

> **Build a custom, headless, single-file Rust daemon (`victus-ctl`).**

Neither `P4R1H/Ohman` nor `theantipopau/omencore` satisfies all five requirements safely out of the box on `8C99`. Both repositories were invaluable for cross-verifying the HP WMI protocol, yet each has concrete gaps or mismatches on this board.

---

## 2. Comparison Matrix

| Requirement / Constraint | `P4R1H/Ohman` (`811078c9`) | `theantipopau/omencore` (`a86ec021`) | `victus-ctl` (Rust) |
|---|---|---|---|
| **1. Power Mode: `Performance`** | **Risky on `8C99`** — classifies `8C99` as `VictusS` and sends **`0x01`** (`src/Platform.cs:233`), while live `8C99` reports `ThermalPolicy = V1` and expects **`0x31`**. | **Partial** — `8C99` is *identity-only* (`UserVerified=false`). | **Full** — verifies `0x28` `thermal_policy == 1`, applies `0x31` + `0x22 [1,1,1,87]`. |
| **2. Smart Performance Gain (`+15 W`)** | **Yes** — `0x29 {FF,FF,FF,base+offset}`. | **No** — `SupportsGpuPowerBoost = false` on `8C99`. | **Full** — `0x29 [FF,FF,FF,50]` + `0x2A` readback verification. |
| **3. Maximum Battery Drain (`40%`)** | **Missing** | **Missing** | **Full** — pure software threshold (`60%` floor, `63%` release hysteresis). |
| **4. Manual / Dynamic Fan Curve (`1800–5800 RPM`)** | **Partial** — 7-point GUI curve scaled to template. | **No (`8C99`)** — `SupportsFanCurves = false`, `SupportsRpmReadback = false`. | **Full** — arbitrary-point 100 RPM interpolation, step IR curve + PPAB protection, `coupled` default + `max_fan_delta=10` `independent` mode, `1..=17` hard-blocked, `25 s` `0x10` keep-alive. |
| **5. Isolated BIOS Undervolt (`-165 mV`)** | **Missing** | **No (`8C99`)** — `SupportsUndervolt = false`; MSR-based rather than HP WMI `0x37`. | **Full** — pure WMI `0x35/0x36/0x37`, default `--dry-run`, writes only with `--confirm-bios-write`. |
| **Headless & Tiny Footprint** | **No** — WPF GUI app. | **Partial** — larger .NET suite. | **Full** — single `~1.3 MB` native Rust binary (`~35 MB WS` including NVIDIA `nvml.dll`). |
| **Secure Boot Compatibility** | Uses Microsoft-signed `PawnIO` for CPU die temp (`8C99` ACPI zone is stuck at `27.9°C`). | Portable mode missed external `IntelMSR.bin`. | Embeds signed `IntelMSR.bin` via `include_bytes!` (zero missing-module failures) + driverless WMI/NVML fallback. |
| **BIOS Update Guard** | None | None | Compares `SMBIOSBIOSVersion` vs `state.json`, warns in Windows Event Log, safe BIOS Auto fallback on consecutive WMI errors. |
| **Thermal Watchdog & Sleep/Wake** | Yes | Partial | Dedicated COM thread `5 s / 95°C` watchdog + `PBT_APMRESUMEAUTOMATIC` + `SERVICE_CONTROL_POWEREVENT`. |

---

## 3. Key Lessons Applied from OSS References

1. **From `P4R1H/Ohman` (`811078c9`):**
   - `8C99` ACPI thermal zone stays stuck at **`27.9°C`** regardless of CPU load (`src/win/Sensors.cs:44`). Never rely on ACPI thermal zones.
   - HP EC replays the last written `0x2E` fan pair for ~2 minutes after keep-alive stops (`docs/research.md:59-79`). Always park fans safely (`safe_exit_park_level = 26`) before calling `0x1A` `fanControlByBios = 1`.
   - Third byte of each `0x2F` fan table triplet is noise level in dB.
2. **From `theantipopau/omencore` (`a86ec021`):**
   - BIOS `F.15+` rejects non-`uint32` (`VT_UI4`) WMI parameters with `Invalid method Parameter(s)`.
   - Portable mode without bundled `IntelMSR.bin` fails MSR initialization even when PawnIO is installed and VBS/HVCI is off — embedding `IntelMSR.bin` eliminates this permanently.
