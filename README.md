# Cheip OS for Samsung Z2 (`SM-Z200F`) (Unofficial Fork)

> **🇮🇩 Pengguna dari Indonesia? [Baca Panduan Lengkap Bahasa Indonesia di sini (README.id.md)](README.id.md)**

> **Unofficial Community Port / Fork** of [Cheip OS](https://github.com/cheipstudio-cmyk/cheip-os) (by Cheip Studio) running **Mainline Linux 7.3.1** on the **Samsung Z2 Tizen** smartphone (`SM-Z200F`, Spreadtrum `SC9830i` / `scx35l`).
>
> This is an **unofficial build** maintained independently by **rakoratsu**. It is not affiliated with Cheip Studio or Samsung Electronics, and does **not** use official Cheip OS OTA channels.

<p align="center">
  <img src="devices/samsung-z2/screenshots/01-lock-basic.png" width="230" alt="Lock Screen (Basic Material 3)" />
  &nbsp;
  <img src="devices/samsung-z2/screenshots/02-home-basic.png" width="230" alt="Home Screen (Basic Material 3)" />
  &nbsp;
  <img src="devices/samsung-z2/screenshots/03-lock-classic2008.png" width="230" alt="Lock Screen (Classic 2008 Theme)" />
</p>
<p align="center">
  <sub>Captured directly from Samsung Z2 (<code>SM-Z200F</code>, 480×800): Basic Material 3 Lock &amp; Home + Classic 2008 live theme.</sub>
</p>

---

## Highlights

- **Non-destructive (keeps stock Tizen + ACL intact):** Internal eMMC (`/dev/mmcblk0*`) is locked **read-only** from early initramfs. Cheip OS runs entirely from your **microSD card**. Only the 8 MB `KERNEL` partition is replaced with the mainline `dzImage`, and you can return to stock Tizen (+ ACL) at any time.
- **No bootloader unlock or custom recovery needed:** Stock Samsung Z2 S-Boot boots the custom `NZIT` `dzImage` directly via Download Mode (`Heimdall`).
- **Plug-and-play Wi-Fi & Bluetooth (no proprietary blobs redistributed):** On first boot, the initramfs safely copies the four SC2331 Marlin firmware/calibration files from your phone's own read-only stock Tizen partition (`/dev/mmcblk0p25:/lib/firmware/`) to your microSD card.
- **Auto-expanding microSD rootfs:** Flash the compact ~1.3 GB image to any **4 GB+ microSD card**; it automatically expands to fill your card on first boot.
- **Built-in 180s hardware failsafe:** If boot fails (e.g., missing/bad microSD), the PMIC hardware watchdog automatically reboots back into Download Mode. Once the Cheip OS shell starts cleanly, it disarms itself automatically.

---

## Hardware Status (`SM-Z200F`, Linux `7.3.1-z2+`)

### Working
- **Display & GPU:** 480×800 LCD (`sprd-dispc` KMS, S6D77A1A01 panel), KTD2801 backlight, Mali-400 MP2 GPU via mainline **Lima + Mesa**
- **Touch & Keys:** Melfas MIP4 touchscreen, capacitive Menu/Back keys, Home, Volume Up/Down, Power key
- **Wi-Fi (2.4 GHz 802.11 b/g/n):** Custom mainline driver for Spreadtrum **SC2331 ("Marlin")** (UART0 FDL + SDIO1 firmware + RF calibration parser + WPA2 STA)
- **Bluetooth (HCI + A2DP):** SC2331 Marlin Bluetooth HCI over 3.25 Mbps UART with Wi-Fi/BT SDIO coexistence, verified with BlueZ + BlueALSA A2DP headphones
- **Audio & 3.5mm Jack:** SC9830i VBC + SC2723 codec (speaker, earpiece, microphone, 3.5mm 3/4-pole auto-switch + headset buttons, 81-step digital Master volume, live speaker ↔ Bluetooth switching)
- **Rear Camera (5MP HI544):** Mainline HI544 CSI-2 + SC9830i DCAM RAW10 capture, live viewfinder, Pro Mode (`EV`, `ISO`, `Shutter`, `WB`, timer), filters (`Normal`, `Analog 35mm`, `B&W`), 5MP JPEG stills & H.264 + AAC video recording
- **Power, Charging & Deep Sleep:** SC2723 fuel gauge, custom SM5701 I2C charger + rear torch/flashlight LED, CPUfreq up to 1.5 GHz, thermal cooling, and safe `mem` suspend-to-RAM
- **Other Hardware:** BMA255 accelerometer (auto-rotate), `sprd_vsp` video decode, USB gadget networking, vibrator, RTC, software reboot to Download Mode (`Settings > System`)

### Extra Features in This Fork
- **Dual UI Theme (Live Switcher):** Switch live between **Basic (Material 3)** and **Classic 2008** in `Settings > Wallpaper & home > Interface theme`
- **Native Messaging Clients:** WhatsApp (`cheip-wa`) & Telegram (`cheip-tg`, QR login + media)
- **Apps & Utilities:** CheipTube v2 (lightweight audio-first YouTube client + offline collections), Wi-Fi File Drop (`:8080`), Color Emoji keyboard, upgraded Files photo/video viewer

> *Note:* `CheipTube`, `cheip-wa`, and `cheip-tg` are unofficial third-party clients included for convenience on low-RAM hardware. Users are responsible for complying with applicable copyright laws and the Terms of Service of those platforms.

### Not Working Yet
- **Cellular modem** (calls, SMS, mobile data)
- **GPS**

> **Model compatibility:** Tested directly on **Samsung Z2 `SM-Z200F` (`SM-Z200F/DD`, CSC `XID`)** with DTB packed for board revisions `0, 1, 2`. Other Z2 variants (`SM-Z200Y` / `SM-Z200M`) share the SC9830 SoC and may work, but are **untested**. **Do NOT flash on Samsung Z1, Z3, or Z4.**

---

## Installation Guide (Windows & Linux)

> **⚠️ SAFETY RULES (READ BEFORE YOU START):**
> 1. **NEVER flash `--BOOT`!** On the Samsung Z2 partition table, `BOOT` holds `spl.img` (the bootloader). **ONLY ever flash `--KERNEL`!**
> 2. **Charge battery to at least 50%** and use a proper **USB data cable** (not a charge-only cable).
> 3. Prepare a **4 GB+ microSD card** (all data on the microSD will be erased; your phone's internal Tizen storage is **not** erased).

---

### Step 1: Note Your Current Software Version (Just in Case)

While your Samsung Z2 is still in Tizen, open **Settings → About device → Software version** and write down the exact build number (for example: `Z200FDDU0BQD2`, or your older ACL firmware build).

You do **not** need stock firmware files to install Cheip OS. This note is just so you know the exact firmware version to download if you ever want to return to stock Tizen (+ ACL) later.

---

### Step 2: Download Release Files & PC Tools

1. **Download the release files** from the [GitHub Releases](https://github.com/rakoratsu/cheip-os-samsung-z2/releases) page:
   - `z2-mainline.dzImage`
   - `cheip-os-samsung-z2-sd.img.xz`
   - `SHA256SUMS.txt`

2. **Install the required PC tools:**
   - **Windows:**
     1. Download & install [Balena Etcher](https://etcher.balena.io/) (or [Rufus](https://rufus.ie/)) to flash the microSD card.
     2. Download Heimdall for Windows ([community Win64 build](https://github.com/tothphu/heimdall_build), or compile from [official source](https://github.com/Benjamin-Dobell/Heimdall)) and extract it to a folder (for example `C:\z2-flash\`).
     3. Download [Zadig](https://zadig.akeo.ie/) (needed once for Heimdall USB driver setup).
     4. Copy **`z2-mainline.dzImage`** into the **same folder as `heimdall.exe`** so the flash command works right away.
   - **Linux:**
     Install `heimdall` using your package manager:
     ```sh
     # Ubuntu / Debian
     sudo apt install heimdall-flash xz-utils

     # Arch Linux / Manjaro
     sudo pacman -S heimdall xz

     # Fedora
     sudo dnf install heimdall xz
     ```

---

### Step 3: Flash the Cheip OS Image to Your microSD Card

*(Optional)* Verify your downloads against `SHA256SUMS.txt`:
- **Windows (PowerShell):**
  ```powershell
  Get-FileHash .\z2-mainline.dzImage, .\cheip-os-samsung-z2-sd.img.xz -Algorithm SHA256
  ```
- **Linux:**
  ```sh
  sha256sum -c SHA256SUMS.txt
  ```

Now write `cheip-os-samsung-z2-sd.img.xz` to your microSD card (**4 GB+**):

- **Windows (GUI, easiest):**
  1. Insert your microSD card into your PC.
  2. Open **Balena Etcher** (or **Rufus**).
  3. Click **Flash from file** → select `cheip-os-samsung-z2-sd.img.xz` (no need to extract it first).
  4. Click **Select target** → choose your microSD card (**double-check it is the right drive!**).
  5. Click **Flash!** and wait until verification finishes. Safely eject the microSD card.

- **Linux (CLI or GUI):**
  - **GUI:** Use **Balena Etcher** or **Raspberry Pi Imager** (*Use custom*).
  - **CLI:** Check your microSD device name with `lsblk` (e.g. `/dev/sdb`, **be 100% sure it is your microSD, NOT your PC disk!**):
    ```sh
    lsblk
    # Replace /dev/sdX with your actual microSD device!
    xz -dc cheip-os-samsung-z2-sd.img.xz | sudo dd of=/dev/sdX bs=4M status=progress conv=fsync
    sync
    ```

Insert the flashed microSD card into your Samsung Z2.

---

### Step 4: Enter Download Mode & Connect to PC

1. **Power off** your Samsung Z2 completely.
2. Press and hold **Volume Down + Home + Power** together until the **Warning / Downloading** screen appears.
3. Press **Volume Up** once to enter **Download Mode**.
4. Connect the phone to your PC with a USB data cable.

Verify your PC detects the phone in Heimdall:

- **Windows (First-time Heimdall driver setup via Zadig):**
  1. Open **Zadig** (Run as Administrator).
  2. Click **Options → List All Devices**.
  3. In the dropdown, select your phone in Download Mode (usually **`Gadget Serial`** or **`Samsung Mobile USB CDC Composite Device`**).
  4. Set the target driver to **`WinUSB`**, then click **Install Driver** (or **Replace Driver**).
  5. Open **PowerShell** or **Command Prompt** in the folder containing `heimdall.exe` and `z2-mainline.dzImage`, then run:
     ```powershell
     .\heimdall.exe detect
     ```
     You should see: `Device detected`.

- **Linux:**
  ```sh
  sudo heimdall detect
  ```
  You should see: `Device detected`.

---

### Step 5: Flash the Mainline Kernel (`--KERNEL` ONLY!)

> **🚨 CRITICAL:** NEVER pass `--BOOT`! ONLY flash `--KERNEL`!

- **Windows (PowerShell / CMD):**
  ```powershell
  .\heimdall.exe flash --KERNEL z2-mainline.dzImage
  ```

- **Linux:**
  ```sh
  sudo heimdall flash --KERNEL z2-mainline.dzImage
  ```

#### What Happens on First Boot
The phone will reboot automatically into Cheip OS on your microSD card (first boot takes ~30–60 seconds):
1. Early boot (`init.sh`) locks internal eMMC **read-only** and automatically copies the 4 SC2331 Marlin Wi-Fi/BT firmware files from your stock Tizen partition into `/lib/firmware/` on the microSD.
2. The microSD partition automatically expands to fill the full capacity of your card (`4 GB+`).
3. Once the Cheip OS interface appears, the 180-second hardware failsafe disarms automatically.

---

## Returning to Stock Tizen (+ ACL)

Because your internal Tizen storage is never modified, you can go back to your original Tizen OS, apps, data, and ACL setup at any time by flashing back the stock kernel (`dzImage`):

1. **Download the matching stock firmware:** Download the `SM-Z200F` stock firmware `.zip` matching the **Software version** you noted earlier (for example from SamFW).
2. **Extract `dzImage` from `BL_*.tar.md5`** *(note: `dzImage` is inside **`BL_*`**, NOT `AP_*`!)*:
   - **Windows (using [7-Zip](https://www.7-zip.org/)):**
     1. Right-click the stock firmware `.zip` → **7-Zip → Open archive**.
     2. Double-click **`BL_Z200F...tar.md5`** inside it.
     3. Extract **`dzImage`** (~5 MB), rename it to **`stock-dzImage`**, and place it in the same folder as `heimdall.exe`.
   - **Linux:**
     ```sh
     unzip SAMFW*_SM-Z200F_*.zip "BL_*.tar.md5"
     tar -xf BL_Z200F*.tar.md5 dzImage
     mv dzImage stock-dzImage
     ```
3. **Enter Download Mode:**
   - Inside Cheip OS: **Settings → System → Restart into Download Mode** (double-tap), **OR**
   - Power off the phone and hold **Volume Down + Home + Power** → confirm with **Volume Up**.
4. **Flash `stock-dzImage` back to `--KERNEL`:**
   - **Windows (PowerShell / CMD):**
     ```powershell
     .\heimdall.exe flash --KERNEL stock-dzImage
     ```
   - **Linux:**
     ```sh
     sudo heimdall flash --KERNEL stock-dzImage
     ```

The phone will reboot straight back into your original Tizen OS (+ ACL) with all internal data intact.

---

## Troubleshooting (FAQ)

- **`heimdall detect` says "Failed to detect compatible download-mode device" (Windows):**
  Make sure the phone is on the blue **Downloading...** screen, try another USB port/cable, open **Zadig → Options → List All Devices**, select `Gadget Serial` / `Samsung Mobile USB...`, and install **`WinUSB`**.
- **Phone automatically reboots back into Download Mode after ~3 minutes:**
  That is the **180-second hardware watchdog failsafe** protecting your phone. It usually means the microSD wasn't detected or `cheip-os-samsung-z2-sd.img.xz` wasn't flashed as a disk image (do not just copy the file onto a FAT32 card; flash it with Balena Etcher, Rufus, or `dd`). Try re-flashing the microSD or using another microSD card.
- **Wi-Fi / Bluetooth didn't turn on during the very first boot:**
  Wait ~15 seconds or reboot once, since the Marlin firmware extraction runs on the first boot from your read-only Tizen eMMC. If your stock Tizen partition was previously wiped, copy the 4 Marlin files manually from your own backup into `/lib/firmware/` on the microSD.
- **Want to use Samsung Odin again on Windows later?**
  While in Download Mode, open Windows **Device Manager**, uninstall the `WinUSB` device (check *Delete the driver software*), reconnect the phone, and reinstall the official Samsung USB Driver.

---

## Building from Source

- Full Samsung Z2 device tree, Kconfig, 17 mainline kernel patches (`0001`–`0017`), `mkdzimage.py`, and build instructions are in [`devices/samsung-z2/`](devices/samsung-z2/README.md).
- Kernel patches apply cleanly on top of **Linux 7.3.1** + the Spreadtrum SC7730 mainline base (`fe4356ef20ea`).
- Upstream Cheip OS documentation lives in [`docs/`](docs/).

---

## Credits & License

- **Upstream OS:** [Cheip OS](https://github.com/cheipstudio-cmyk/cheip-os) by **Cheip Studio** (Eugenio Casale)
- **Spreadtrum SC7730/SC8830 Mainline Base:** Community mainline contributors
- **Samsung Z2 Port & Fork Features:** `rakoratsu`
- **License:** [GPL-3.0-or-later](LICENSE) (kernel patches under Linux GPL-2.0)
