# Samsung Z2 (`samsung-z2`, SM-Z200F)

Mainline Linux 7.3.1 + Cheip OS port for the **Samsung Z2 Tizen** smartphone
(**SM-Z200F**, Spreadtrum **SC9830i / `scx35l`**, 4× Cortex-A7 @ 1.5 GHz,
Mali-400 MP2, 1 GB RAM, 480×800 LCD, 8 GB eMMC + microSD).

Stock Tizen internal storage (`/dev/mmcblk0*`) is kept strictly read-only at
boot. Only the 8 MB `KERNEL` partition is replaced with the mainline `dzImage`;
Cheip OS runs from microSD and can be reverted to stock Tizen at any time by
flashing back the backed-up stock `dzImage` via Heimdall.

## Hardware Status

Tested live on `SM-Z200F/DD` (`Z200FDDU0BQD2`) running Linux `7.3.1-z2+`:

- **Works:**
  - **Display (480×800):** `sprd-dispc` KMS takeover (S6D77A1A01 panel), KTD2801 single-wire backlight
  - **GPU:** Mali-400 MP2 via mainline `lima` + Mesa (`linuxkms-skia-opengl`)
  - **Touchscreen & Keys:** Melfas MIP4 touch + capacitive Menu/Back touch keys, SC9830i keypad (Vol+, Home), GPIO Vol-, SC2723 Power key
  - **Wi-Fi (2.4 GHz 802.11 b/g/n):** Spreadtrum SC2331 ("Marlin") driver written from scratch for Linux 7.3 (`drivers/net/wireless/sprd/sc2331_*.c`) — UART0 Stage-1 HDLC FDL, SDIO1 48 MHz Stage-2 firmware loader, 132-key INI RF calibration parser, `cfg80211` WPA2 STA (single-band 2.4 GHz hardware)
  - **Bluetooth (HCI + A2DP Audio):** SC2331 Marlin Bluetooth HCI over serdev UART0 at 3.25 Mbps (`sc2331_bt.c`, PSKEY 0xFCA0 upload, non-blocking BT wakeup + `SDIO_CCCR_ABORT` coexistence with Wi-Fi), verified live with BlueZ + BlueALSA A2DP TWS headphones
  - **Audio & 3.5mm Headset Jack:** SC9830i VBC + SC2723 rev `0xc1` codec (speaker with Class-D PA, earpiece, 3.5mm 3-pole/4-pole auto-switch + 4 headset buttons via `pmic_eic` 8/3 & ADC20, microphone, 81-step VBC digital `DADGCTL` `Master Playback Volume` with `-4.5 dB` SC2723 Class-G HP analog tuning for linear 3.5mm slider scaling, ALSA `asym` + `dmix` concurrency, and live `ALSA_CONFIG_PATH` switching to/from BlueALSA)
  - **Rear Camera (5MP HI544):** Hynix HI544 5MP CSI-2 sensor (`drivers/media/i2c/hi544.c`) + SC9830i DCAM Path 0 RAW10 capture (`sc7730-dcam.c`) with 4-core L1-cached burst-copy live viewfinder (~20–24 FPS), zero-copy `SharedPixelBuffer` tiled rotation, minimal iOS-style UI (Flash/Torch, `PRO` drawer, 3×3 Grid, `VIDEO · FOTO` switcher, `Normal / Analog 35mm / B&W` filters, physical Volume shutter), **Pro Mode** for photo & video (`EV`, `ISO` priority/manual, `Shutter` priority/manual, `WB` presets, `3s/10s` countdown timer, video quality CRF, mic toggle, live HUD telemetry), `2592×1944` 5MP JPEG still capture, and real-time H.264 `.mp4` + 48 kHz AAC mic video recording
  - **Battery, Charging, Deep Sleep & Flashlight:** SC2723 fuel gauge + Silicon Mitus SM5701 I2C charger (`sm5701-charger`) + rear torch LED (`/sys/class/leds/white:torch`) + hardware-aware `cheip-helper` standby (1-core 768 MHz `powersave` on screen off) + SC2331 SDIO `MMC_PM_KEEP_POWER` & `data_irq` wakeup for safe `mem` suspend-to-RAM
  - **Sensors, Video Decode & Thermals:** Calibrated BMA255 accelerometer (`mount-matrix` for auto-rotate), `sprd_vsp` hardware video decoder (`/dev/sprd_vsp`), CPUfreq thermal cooling (`cooling_device0`) + AP board thermistor (`ap-thermal`), USB gadget (`dwc2` + SM5504 MUIC), SC2723 vibrator, RTC, CPUfreq up to 1.5 GHz, PMIC hardware watchdog failsafe (`sprd-restart`), reboot to Download Mode (`echo download > /sys/module/restart/parameters/mode`)
  - **Native Apps & Shell Enhancements:** Color Emoji keyboard (`font-noto-emoji` + 6-category picker), CheipTube v2 (audio-first + offline + Koleksi), WhatsApp Native v2 (`whatsmeow` + call notifications), Telegram Native v2 (`gotd/td` + QR login + full media/mute/pin/archive/reply), Wi-Fi File Drop (`:8080` local browser file transfer), and upgraded **Files** media viewer (unified photo+video Camera Roll, async photo decode, smooth 480p video playback with `-5s/+5s` seek & replay, in-viewer delete, and long-press multi-select on videos)
- **Missing:** Cellular modem, GPS.

## What's Here

- [`device.json`](device.json) & [`install.json`](install.json): Cheip OS device metadata and install instructions.
- [`APKBUILD`](APKBUILD) + `files/`:
  - `files/shell.env`: `SLINT_BACKEND=linuxkms-skia-opengl`, `SLINT_SCALE_FACTOR=1.3333`, `LIBSEAT_BACKEND=noop`, `CHEIP_AUDIO_SINK=alsasink`, `GST_PLUGIN_FEATURE_RANK=pulsesink:0,pipewiresink:0,alsasink:300`, and `ALSA_CONFIG_PATH=/usr/share/alsa/alsa.conf:/etc/asound.conf` so long-lived apps reload `/etc/asound.conf` when switching between speaker and Bluetooth.
  - `files/60-z2-audio.conf`: ALSA `asym` + two-stage `plug` + `dmix` config aligned to `sprd-pcm-dma`'s 640-byte burst constraint (`period_size 1600`, `buffer_size 6400`), allowing concurrent playback and microphone capture while letting `/etc/asound.conf` override `!default` for BlueALSA.
  - `files/60-z2-alsa.sh`: exports `ALSA_CONFIG_PATH` for shell/Wayland apps.
  - `files/50-z2-wifi.conf`: disables NetworkManager scan MAC randomization and Wi-Fi powersave, sets PMF optional for SC2331 Marlin compatibility.
  - `files/00-z2-safety.start`: enforces read-only eMMC, sets permissions (`/dev/dri/*`, `/sys/class/leds/*/brightness`, audio), applies 1.5 GHz CPU cap and ALSA defaults, cleans stale `usb0`, and disarms the 180 s hardware failsafe once `/var/lib/cheip/z2-boot-verified` exists.
- [`boot/`](boot/):
  - `mkdzimage.py` / `verify_dzimage.py`: packs and validates the Samsung Tizen `NZIT` `dzImage` + `SPRD` `dt.img` container (`4.6 MiB / 8.00 MiB`).
  - `init.sh`: minimal BusyBox initramfs script that protects eMMC RO, arms the 180 s watchdog, switches root to the microSD Cheip OS ext4 partition, and falls back to a USB ACM/NCM rescue shell if no microSD rootfs is found.
- [`kernel/`](kernel/):
  - `z2.config`: complete Kconfig fragment for Linux `7.3.1` (`allnoconfig` base).
  - `0001`–`0017`: clean numbered patches on top of the SC7730/SC8830 mainline base (`fe4356ef20ea`), adding SC9830i SoC/DT support, Samsung Z2 board DT, SC2723 audio/headset/VBC digital Master volume/vibrator/PMIC, SM5701 charger + torch LED, SC2331 Marlin Wi-Fi + Bluetooth HCI & SDIO coexistence + disconnect/beacon-loss recovery, HI544 5MP rear camera + SC9830i DCAM Path 0 RAW10, BMA255 mount-matrix, `sprd_vsp`, AP thermistor + CPUfreq thermal cooling, and safe `mem` suspend-to-RAM (SC2331 SDIO PM, SDHCI PM, `vddsdcore`).
- [`shell/cheip-shell-samsung-z2.patch`](shell/cheip-shell-samsung-z2.patch):
  - Optional upstream shell enhancement (for a separate shell PR per `docs/PORTING.md`): maps physical Android/Tizen keys (`KEY_HOMEPAGE`/`KEY_HOME`, `KEY_BACK`, `KEY_APPSELECT`/`KEY_MENU`), adds a native V4L2 RAW10 Camera app (Normal / Analog / B&W filters + 720p video recording), adds a double-tap **Restart into Download Mode** button in **Settings > System**, adds seamless mid-song speaker ↔ BlueALSA audio output switching (`reopen_audio`), prevents UI lock/unlock ticks from killing active BlueALSA A2DP playback, enhances the Quick Settings shade (Volume slider, Lock Screen button, long-press tiles to open Settings), and adds Z2 browser/background-audio enhancements (`cheip-web` YouTube HLS 240p/360p/480p + background audio handoff + desktop UA toggle).

## Marlin Firmware (Not Redistributed)

Vendor blobs are **not** included in this repository. Copy the four SC2331 Marlin files from your own Samsung Z2 stock Tizen filesystem (or eMMC backup) into `/lib/firmware/` on the Cheip OS microSD card:

- `/lib/firmware/sc2331_fdl.bin` (from stock `wcnfdl.bin`)
- `/lib/firmware/sc2331_fw.bin` (from stock `wcnmodem.bin`)
- `/lib/firmware/scx35_pikeavivaltove_3M_MARLIN_connectivity_configure.ini`
- `/lib/firmware/scx35_pikeavivaltove_3M_MARLIN_connectivity_calibration.ini`

## Building & Flashing

1. Apply `kernel/0001-*.patch` through `kernel/0017-*.patch` onto Linux 7.3.1 + the SC7730 base (`fe4356ef20ea`).
2. Configure with `KCONFIG_ALLCONFIG=kernel/z2.config make ARCH=arm LLVM=1 allnoconfig` (set `CONFIG_INITRAMFS_SOURCE` to an initramfs list containing `boot/init.sh` and a static ARMv7 `busybox`).
3. Build `zImage` and `unisoc/sc9830-samsung-z2.dtb`, then pack & verify:
   ```sh
   python3 boot/mkdzimage.py --zimage arch/arm/boot/zImage \
       --dtb arch/arm/boot/dts/unisoc/sc9830-samsung-z2.dtb \
       -o z2-mainline.dzImage
   python3 boot/verify_dzimage.py z2-mainline.dzImage
   ```
4. Boot the Z2 into Download Mode (**Volume Down + Home + Power**) and flash **only** `--KERNEL` (never `--BOOT`):
   ```sh
   sudo heimdall flash --KERNEL z2-mainline.dzImage
   ```
5. After confirming the first boot over USB SSH (`172.16.42.1`), disarm the 180 s hardware watchdog failsafe and mark the boot verified:
   ```sh
   echo 0 > /sys/module/restart/parameters/failsafe
   touch /var/lib/cheip/z2-boot-verified
   ```
