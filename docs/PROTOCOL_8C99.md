# PROTOCOL_8C99 — HP Victus 16-r1049nt (`8C99`, BIOS `F.15`) WMI Protocol Specification

All opcodes, payload layouts, and hardware measurements below were cross-verified against:
1. OGH `1101.2612.3.0` behavior on live `8C99` hardware
2. `P4R1H/Ohman` (`811078c9`) and `theantipopau/omencore` (`a86ec021`)
3. Direct read/write hardware verification via `victus-ctl` on `8C99` (BIOS `F.15`)

---

## 1. Hardware & Firmware Identity

| Field | Value |
|---|---|
| Model | Victus by HP Gaming Laptop 16-r1049nt (`16-r1xxx`) |
| `Win32_BaseBoard.Product` / `Version` | **`8C99`** / `10.33` |
| `Win32_BIOS.SMBIOSBIOSVersion` | **`F.15`** (Insyde, `2025-01-13`) |
| CPU | `Intel(R) Core(TM) i5-14500HX` |
| GPU | `NVIDIA GeForce RTX 4060 Laptop GPU` |
| `ThermalPolicyVersion` (`0x28 data[3]`) | **`V1`** (`1`) |
| `IsSwFanControlSupport` (`0x28 data[4] & 0x01`) | **`True`** |
| `IsTwoBytePL4Support` (`0x28 data[4] & 0x10`) | **`False`** |
| `DefaultPL4` (`0x28 data[5]`) | **`200 W`** (`0xC8`) |
| `ShippingAdapterPowerRating` (`0x28 data[0..2]`) | **`230 W`** (`0x00E6`) |
| `DefaultConcurrentTdp` (`0x28 data[8]`) | **`35 W`** (`0x23`) — max `+15 W` = **`50 W`** (`0x32`) |
| `temperatureThrottlingPerformance` | **`95°C`** |

---

## 2. WMI Transport (`root\WMI\hpqBIntM`)

- **Namespace:** `root\WMI`
- **Class:** `hpqBIntM` (requires Administrator / `LocalSystem`)
- **Output size methods:** `hpqBIOSInt0`, `hpqBIOSInt4`, `hpqBIOSInt128`, `hpqBIOSInt1024`, `hpqBIOSInt4096`
- **Input struct (`hpqBDataIn`):**
  - `Sign`: `UInt8[4]` = `[0x53, 0x45, 0x43, 0x55]` (`"SECU"`)
  - `Command`: `UInt32` = `0x20008` (`131080`)
  - `CommandType`: `UInt32` = opcode
  - `Size`: `UInt32` = payload length
  - `hpqBData`: `UInt8[]`

> **BIOS `F.15+` Requirement:** `Command`, `CommandType`, and `Size` **must** be marshalled as explicit **`VT_UI4` (`u32`)**; signed/enum values trigger `Invalid method Parameter(s)`.

### Return Codes (`rwReturnCode`)
| Code | Meaning |
|---|---|
| `0` | `OK` |
| `3` | Unsupported / unknown command |
| `5` | `HPWMI_RET_INVALID_PARAMETERS` (wrong input/output size) |
| `6` | Unsupported OC control ID |
| `46` | Fan write refused |

---

## 3. Verified Opcodes (`Command = 0x20008`)

| Function | Opcode | In Size | Out Size | Verified Payload / Behavior |
|---|---|---|---|---|
| Keep-Alive / Fan Count | `0x10` | `4` | `4` | `[0,0,0,0]` — `victus-ctl` sends every `25 s` alongside `0x2E` refresh |
| Set Thermal Mode (Policy V1) | `0x1A` | `4` | `4` | `[0xFF, mode, fanControlByBios, 0x00]`; `0x30` Default, `0x31` Performance, `0x50` Cool (`0x01` is **not** used on Policy V1!). **Note:** `0x1A` resets `0x29` concurrent TDP to `35 W` and needs settle time before `0x29` takes effect (OGH waits `~930–2070 ms`). `victus-ctl v1.1.1+` applies **`0x1A` → `500 ms` → `0x22` → `50 ms` → `0x29` → `300 ms` → `0x2A` verify** (up to 3 retries + periodic `120 s` drift self-healing). |
| Get GPU Power | `0x21` | `4` | `4` | `[cTGP, PPAB, dState, gpsTempC]` (live: `[01, 01, 01, 57]` = `87°C`) |
| Set GPU Power | `0x22` | `4` | `4` | `[01, 01, 01, 87]` (AC max), `[01, 00, 01, 87]` (DC or IR `>= 55°C` overheat) |
| Read Thermal Sensor | `0x23` | `4` | `4` | `[idx,0,0,0]` → `data[0]` °C (`0`=IR, `1`=Ambient, `2`=PCH, `3`=VR, `4`=NbAmbient) |
| Get Max Fan | `0x26` | `4` | `4` | `[0,0,0,0]` → `data[0]` (`0`/`1`) |
| Set Max Fan | `0x27` | `1` (or `4`) | `4` | `[0]` off / `[1]` on |
| Get System Design Data | `0x28` | `4` | `128` | `data[3]`=policy (`1`=V1), `data[4]`=flags, `data[5]`=def PL4, `data[8]`=def concurrent TDP (`35 W`) |
| Set Power Limits / Gain | `0x29` | `4` | `4` | `[PL1, PL2, PL4, concurrentTdp]`, `0xFF` = unchanged. `+15 W` gain: `[0xFF, 0xFF, 0xFF, 0x32]` (`50 W`). On battery (DC), `8C99` BIOS intentionally clamps requested `35 W` to `30 W`. |
| Get Power Data | `0x2A` | `0` | `128` | `data[6]`=PL4, `data[7]`=concurrentTdp (`0x32` = `50 W`, `0x23` = `35 W`, `0x1E` = `30 W` DC clamp) |
| Get Fan Types | `0x2C` | `4` | `128` | Live: `[21 00 ...]` (2 fans: CPU + GPU) |
| Get Fan Levels | `0x2D` | `4` | `128` | `data[0]`=Fan1, `data[1]`=Fan2 (×100 RPM) |
| Set Fan Levels | `0x2E` | `128` | `4` | `buf[0]=fan1, buf[1]=fan2`. **Verified independent dual-fan support:** `[20, 35]` reads back `2000/3500 RPM` (`delta=+15`). |
| Get Firmware Fan Table | `0x2F` | `4` | `128` | `42` entries: `#00: 0/0 (15 dB)`, `#01: 18/21 (25 dB)` → `#41: 58/61 (52 dB)`. Levels `1..=17` do not exist in firmware. |
| OC Capability Monitor | `0x35` | `4` | `128` | `ID=0`: `rc=0, data[2]=1` (supported); `ID=2,3,4`: `rc=6` |
| OC / Undervolt Read | `0x36` | `4` | `128` | `ID=3`: `rc=0`, `[00 03 sign mag_hi mag_lo min_hi min_lo max_hi max_lo]` (live: **`-165 mV`**, max `500 mV`). `ID=0,1,4..15`: `rc=6` |
| OC / Undervolt Write | `0x37` | `128` | `4` | **Isolated recovery only** (`--confirm-bios-write`): `[00, 03, sign, mag_hi, mag_lo, 0...]` (`sign=0` negative). Never called by daemon/service. |

---

## 4. Key Hardware Behaviors Verified Live

1. **Maximum Battery Drain (`40%`) is NOT a WMI command:** It is a software battery percentage floor (`100 - 40 = 60%`) implemented in OGH's `AdaptivePowerControlV1`. `victus-ctl` mirrors it via `GetSystemPowerStatus` (`< 60%` → `0 W` gain, `>= 63%` → `15 W` gain).
2. **IR Chassis Curve is Step-Based, NOT Linear:** `40 <= IR < 55°C` → `0`; `IR >= 55°C` → `3900 RPM` (release `<= 53°C`) plus temporary PPAB disable (`0x22 [1,0,1,87]`).
3. **ACPI Thermal Zone is Frozen:** `MSAcpi_ThermalZoneTemperature` (`TZ00_0`) stays stuck at **`27.9°C`**. `victus-ctl` uses Microsoft-signed **PawnIO (`v2.1.0+`, embedded `IntelMSR.bin`, read-only MSR `0x1A2`/`0x1B1`)** as primary CPU temperature. When PawnIO is unavailable, `victus-ctl` **never** disguises `WMI 0x23[2] PCH` (`~76–78°C` at idle), `IR`, or `NVML GPU` as CPU package temp — it keeps all channels strictly typed and enters explicit **CPU Degraded Mode** (`safe_floor` or `bios_auto`).
4. **~120 s EC Handover Window:** After `0x1A` `fanControlByBios = 1`, HP EC replays the last written `0x2E` level pair until keep-alive expires. Always park fans safely (`safe_exit_park_level = 26`) before releasing control to BIOS.
5. **Independent Dual Fan Confirmed:** Although OGH couples `Fan2 = Fan1 + 3`, `8C99` accepts independent `[Fan1, Fan2]` values via `0x2E`. `victus-ctl` defaults to `coupled` and offers `independent` guarded by `max_fan_delta = 10`.
6. **Hardcoded Hardware Fan Limits (`v1.1.0`):** Independent of `config.toml`, both config validation and `wmi_bios::set_fan_levels` enforce `HW_MIN_ACTIVE_LEVEL = 18` (`1..=17` blocked), `HW_MAX_FAN1_LEVEL = 58`, and `HW_MAX_FAN2_LEVEL = 61`.
7. **Compatibility Identity & BIOS Policy (`v1.1.0`):** `(board_id, thermal_policy == 1, bios_version)` is evaluated against `[system].verified_bios_versions` (default `["F.15"]`) using `bios_policy`: `"warn_and_verify"` (warns via Event ID `2001` and checks `0x28` + strict `rwReturnCode`) or `"strict"` (blocks writes on unverified BIOS versions until added after `probe`).
