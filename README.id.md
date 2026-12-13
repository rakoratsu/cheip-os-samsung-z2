# Cheip OS untuk Samsung Z2 (`SM-Z200F`) (Unofficial Fork)

> **🇬🇧 English version: [README.md](README.md)**

> **Port / Fork Komunitas (Tidak Resmi)** dari [Cheip OS](https://github.com/cheipstudio-cmyk/cheip-os) (oleh Cheip Studio) menggunakan **Mainline Linux 7.3.1** untuk smartphone **Samsung Z2 Tizen** (`SM-Z200F`, Spreadtrum `SC9830i` / `scx35l`).
>
> Build ini adalah **fork tidak resmi** yang dikelola secara mandiri oleh **rakoratsu**. Tidak berafiliasi dengan Cheip Studio maupun Samsung Electronics, dan **tidak** terhubung ke kanal OTA resmi Cheip OS.

<p align="center">
  <img src="devices/samsung-z2/screenshots/01-lock-basic.png" width="230" alt="Lock Screen (Basic Material 3)" />
  &nbsp;
  <img src="devices/samsung-z2/screenshots/02-home-basic.png" width="230" alt="Home Screen (Basic Material 3)" />
  &nbsp;
  <img src="devices/samsung-z2/screenshots/03-lock-classic2008.png" width="230" alt="Lock Screen (Tema Classic 2008)" />
</p>
<p align="center">
  <sub>Screenshot asli langsung dari Samsung Z2 (<code>SM-Z200F</code>, 480×800): Lock &amp; Home tema Basic Material 3 + tema live Classic 2008.</sub>
</p>

---

## Kenapa Aman Dicoba (Termasuk Buat yang Menjaga Tizen + ACL)?

- **Penyimpanan internal Tizen (eMMC) sama sekali tidak dihapus:** Sejak awal boot, semua partisi eMMC (`/dev/mmcblk0*`) langsung dikunci **read-only**. Cheip OS berjalan 100% dari **kartu microSD**. Di internal yang diganti **cuma partisi `KERNEL` (8 MB)** saja, dan kapan pun bisa balik ke Tizen + ACL.
- **Tanpa Unlock Bootloader (UBL) & tanpa Custom Recovery (TWRP):** Bootloader bawaan Samsung Z2 langsung bisa menjalankan kernel custom lewat Download Mode (`Heimdall`).
- **Wi-Fi & Bluetooth langsung jalan tanpa blob proprietary di repo:** Pada boot pertama, `init.sh` otomatis menyalin 4 file firmware SC2331 Marlin dari partisi Tizen eMMC milik HP kamu sendiri (secara *read-only*) ke microSD.
- **Otomatis perluas kapasitas microSD:** Cukup flash image ~1,3 GB ke kartu microSD ukuran berapa pun (**minimal 4 GB**), nanti kapasitasnya otomatis meluas di boot pertama.
- **Anti-brick (Hardware Watchdog 180 detik):** Kalau boot gagal (misal microSD tidak terbaca), HP otomatis reboot kembali ke Download Mode setelah 3 menit. Jika Cheip OS berhasil tampil normal, watchdog otomatis nonaktif.

---

## Status Hardware (`SM-Z200F`, Linux `7.3.1-z2+`)

### Berjalan Normal
- **Layar & GPU:** LCD 480×800 (`sprd-dispc` KMS, panel S6D77A1A01), backlight KTD2801, GPU Mali-400 MP2 pakai driver open-source **Lima + Mesa**
- **Touchscreen & Tombol:** Touch Melfas MIP4, tombol sentuh Menu/Back, Home, Volume Atas/Bawah, Power
- **Wi-Fi (2,4 GHz 802.11 b/g/n):** Driver mainline khusus Spreadtrum **SC2331 ("Marlin")**
- **Bluetooth (HCI + A2DP):** Bluetooth 3,25 Mbps dengan koeksistensi Wi-Fi/BT, sudah dites dengan TWS/headset A2DP
- **Audio & Jack 3,5mm:** Speaker, earpiece, mikrofon, jack 3,5mm (3-pole/4-pole + tombol headset), kontrol volume halus 81 langkah, pindah output speaker ↔ Bluetooth langsung
- **Kamera Belakang 5MP (HI544):** Live viewfinder, **Pro Mode** (`EV`, `ISO`, `Shutter`, `WB`, timer), filter (`Normal`, `Analog 35mm`, `B&W`), foto 5MP JPEG, dan rekam video H.264 + audio AAC
- **Baterai, Charging & Deep Sleep:** Fuel gauge SC2723, charger + senter belakang SM5701, CPUfreq sampai 1,5 GHz, thermal cooling, dan Deep Sleep (`mem` suspend-to-RAM)
- **Lainnya:** Auto-rotate (BMA255), hardware video decode (`sprd_vsp`), USB networking, getar, RTC, reboot ke Download Mode dari menu Settings

### Fitur Tambahan di Fork Ini
- **Ganti Tema Live (Dual UI):** Bisa ganti langsung antara **Basic (Material 3)** dan **Classic 2008** di `Settings → Wallpaper & home → Interface theme`
- **Chat Native:** WhatsApp (`cheip-wa`) & Telegram (`cheip-tg`, login QR + media)
- **Aplikasi & Utilitas:** CheipTube v2 (klien YouTube ringan audio-first + koleksi offline), Wi-Fi File Drop (`:8080`), keyboard Color Emoji, viewer foto & video Files yang diperbarui

> *Catatan:* `CheipTube`, `cheip-wa`, dan `cheip-tg` adalah klien pihak ketiga tidak resmi yang disertakan agar ringan dijalankan di perangkat ber-RAM 1 GB. Penggunaan sepenuhnya menjadi tanggung jawab masing-masing pengguna sesuai hukum hak cipta dan Ketentuan Layanan (ToS) platform terkait.

### Belum Berjalan
- **Modem seluler** (telepon, SMS, data seluler)
- **GPS**

> **Kompatibilitas seri:** Dites langsung di **Samsung Z2 `SM-Z200F` (`SM-Z200F/DD`, resmi Indonesia / CSC `XID`)** untuk semua revisi board (`rev 0, 1, 2`). Seri Z2 regional lain (`SM-Z200Y` / `SM-Z200M`) memakai chipset sama dan berpeluang bisa, tetapi **belum dites langsung**. **JANGAN flash di Samsung Z1, Z3, atau Z4!**

---

## Panduan Instalasi (Windows & Linux)

> **⚠️ ATURAN KESELAMATAN (WAJIB BACA SEBELUM MULAI):**
> 1. **JANGAN PERNAH flash ke `--BOOT`!** Di Samsung Z2, partisi `BOOT` adalah `spl.img` (bootloader). **HANYA pernah flash ke `--KERNEL`!**
> 2. **Isi baterai minimal 50%** dan gunakan **kabel data USB yang bagus** (bukan kabel cas saja).
> 3. Siapkan **kartu microSD minimal 4 GB** (seluruh data di microSD akan terhapus; data di memori internal Tizen **aman & tidak terhapus**).

---

### Step 1: Catat Versi Software Saat Ini (Untuk Jaga-Jaga)

Saat HP masih di Tizen, buka **Settings → About device → Software version** lalu catat kode versinya (contoh: `Z200FDDU0BQD2`, atau versi lama yang masih support ACL).

Kamu **tidak perlu** mengunduh file firmware stok untuk memasang Cheip OS. Catatan ini hanya untuk jaga-jaga supaya tahu versi firmware yang tepat jika suatu saat nanti ingin kembali ke Tizen (+ ACL).

---

### Step 2: Unduh File Rilis & Siapkan Alat di PC

1. **Unduh 3 file rilis** dari halaman [GitHub Releases](https://github.com/rakoratsu/cheip-os-samsung-z2/releases):
   - `z2-mainline.dzImage`
   - `cheip-os-samsung-z2-sd.img.xz`
   - `SHA256SUMS.txt`

2. **Pasang aplikasi yang dibutuhkan di PC:**
   - **Di Windows:**
     1. Unduh & install [Balena Etcher](https://etcher.balena.io/) (atau [Rufus](https://rufus.ie/)) untuk menulis image ke microSD.
     2. Unduh Heimdall untuk Windows ([build Win64 komunitas](https://github.com/tothphu/heimdall_build), atau compile dari [source resmi](https://github.com/Benjamin-Dobell/Heimdall)) lalu ekstrak ke satu folder (misalnya `C:\z2-flash\`).
     3. Unduh [Zadig](https://zadig.akeo.ie/) (dipakai sekali saja untuk pasang driver USB Heimdall).
     4. Salin file **`z2-mainline.dzImage`** ke **folder yang sama dengan `heimdall.exe`** agar perintah flash nanti bisa langsung dijalankan.
   - **Di Linux:**
     Pasang `heimdall` lewat package manager distro kamu:
     ```sh
     # Ubuntu / Debian
     sudo apt install heimdall-flash xz-utils

     # Arch Linux / Manjaro
     sudo pacman -S heimdall xz

     # Fedora
     sudo dnf install heimdall xz
     ```

---

### Step 3: Tulis Image Cheip OS ke Kartu microSD

*(Opsional)* Pastikan file unduhan tidak korup dengan cek SHA256 terhadap `SHA256SUMS.txt`:
- **Di Windows (PowerShell):**
  ```powershell
  Get-FileHash .\z2-mainline.dzImage, .\cheip-os-samsung-z2-sd.img.xz -Algorithm SHA256
  ```
- **Di Linux:**
  ```sh
  sha256sum -c SHA256SUMS.txt
  ```

Sekarang tulis `cheip-os-samsung-z2-sd.img.xz` ke kartu microSD (**minimal 4 GB**):

- **Di Windows (paling mudah pakai Balena Etcher / Rufus):**
  1. Colokkan kartu microSD ke PC pakai card reader.
  2. Buka **Balena Etcher** (atau **Rufus**).
  3. Klik **Flash from file** → pilih file `cheip-os-samsung-z2-sd.img.xz` (tidak perlu diekstrak dulu).
  4. Klik **Select target** → pilih kartu microSD kamu (**cek ulang jangan sampai salah pilih drive!**).
  5. Klik **Flash!** dan tunggu sampai proses verifikasi selesai, lalu *Safely Eject*.

- **Di Linux (GUI atau Terminal):**
  - **GUI:** Pakai **Balena Etcher** atau **Raspberry Pi Imager** (*Use custom*).
  - **Terminal:** Cek nama device microSD dengan `lsblk` (misalnya `/dev/sdb`, **pastikan 100% itu kartu microSD, bukan SSD/HDD laptop!**):
    ```sh
    lsblk
    # Ganti /dev/sdX dengan device microSD kamu!
    xz -dc cheip-os-samsung-z2-sd.img.xz | sudo dd of=/dev/sdX bs=4M status=progress conv=fsync
    sync
    ```

Setelah selesai, pasang kartu microSD tersebut ke dalam Samsung Z2.

---

### Step 4: Masuk Download Mode & Hubungkan ke PC

1. **Matikan HP** Samsung Z2 sepenuhnya.
2. Tekan dan tahan tombol **Volume Bawah + Home + Power** secara bersamaan sampai muncul layar **Warning / Downloading**.
3. Tekan tombol **Volume Atas** sekali untuk masuk **Download Mode**.
4. Sambungkan HP ke PC menggunakan kabel data USB.

Pastikan HP terbaca oleh Heimdall:

- **Di Windows (Wajib sekali saja saat pertama kali pakai Heimdall, pasang driver via Zadig):**
  1. Buka **Zadig** (klik kanan → *Run as Administrator*).
  2. Klik menu atas **Options → List All Devices**.
  3. Di daftar dropdown, pilih perangkat HP kamu (biasanya tertulis **`Gadget Serial`** atau **`Samsung Mobile USB CDC Composite Device`**).
  4. Pastikan target driver di sebelah kanan adalah **`WinUSB`**, lalu klik **Install Driver** (atau **Replace Driver**).
  5. Buka **PowerShell** atau **Command Prompt** di folder tempat `heimdall.exe` dan `z2-mainline.dzImage` berada, lalu jalankan:
     ```powershell
     .\heimdall.exe detect
     ```
     Jika berhasil akan muncul tulisan: `Device detected`.

- **Di Linux:**
  ```sh
  sudo heimdall detect
  ```
  Jika berhasil akan muncul tulisan: `Device detected`.

---

### Step 5: Flash Kernel Mainline (`--KERNEL` SAJA!)

> **🚨 PERINGATAN PENTING:** JANGAN PERNAH pakai `--BOOT`! HANYA `--KERNEL`!

- **Di Windows (PowerShell / CMD):**
  ```powershell
  .\heimdall.exe flash --KERNEL z2-mainline.dzImage
  ```

- **Di Linux:**
  ```sh
  sudo heimdall flash --KERNEL z2-mainline.dzImage
  ```

#### Apa yang Terjadi Saat Boot Pertama?
HP akan otomatis restart dan booting ke Cheip OS di microSD (boot pertama butuh sekitar 30–60 detik):
1. `init.sh` mengunci eMMC internal **read-only** dan otomatis menyalin 4 file firmware Wi-Fi/BT Marlin dari Tizen stok ke `/lib/firmware/` di microSD.
2. Partisi microSD otomatis meluas mengikuti kapasitas penuh kartu SD kamu.
3. Begitu tampilan Cheip OS muncul, watchdog 180 detik otomatis nonaktif.

---

## Kembali ke Tizen Stok (+ ACL)

Karena memori internal Tizen sama sekali tidak diubah, kamu bisa kembali ke Tizen, aplikasi, data, dan ACL kamu kapan saja cukup dengan mem-flash ulang kernel bawaannya (`dzImage`):

1. **Unduh stock firmware yang sesuai:** Unduh file stock firmware `.zip` untuk `SM-Z200F` dengan **versi Software** yang kamu catat sebelumnya (misalnya dari SamFW).
2. **Ekstrak `dzImage` dari `BL_*.tar.md5`** *(catatan: `dzImage` ada di dalam **`BL_*`**, BUKAN `AP_*`!)*:
   - **Di Windows (pakai [7-Zip](https://www.7-zip.org/)):**
     1. Klik kanan file `.zip` stock firmware → **7-Zip → Open archive**.
     2. Klik ganda **`BL_Z200F...tar.md5`** di dalamnya.
     3. Ekstrak file **`dzImage`** (~5 MB), ubah namanya menjadi **`stock-dzImage`**, lalu taruh di folder yang sama dengan `heimdall.exe`.
   - **Di Linux:**
     ```sh
     unzip SAMFW*_SM-Z200F_*.zip "BL_*.tar.md5"
     tar -xf BL_Z200F*.tar.md5 dzImage
     mv dzImage stock-dzImage
     ```
3. **Masuk ke Download Mode:**
   - Dari dalam Cheip OS: **Settings → System → Restart into Download Mode** (ketuk dua kali), **ATAU**
   - Matikan HP lalu tahan **Volume Bawah + Home + Power** → konfirmasi **Volume Atas**.
4. **Flash balik `stock-dzImage` ke `--KERNEL`:**
   - **Di Windows (PowerShell / CMD):**
     ```powershell
     .\heimdall.exe flash --KERNEL stock-dzImage
     ```
   - **Di Linux:**
     ```sh
     sudo heimdall flash --KERNEL stock-dzImage
     ```

HP akan langsung boot balik ke Tizen (+ ACL) dengan seluruh data internal tetap utuh seperti semula.

---

## Pemecahan Masalah (FAQ Pemula)

- **`heimdall detect` gagal mendeteksi HP di Windows:**
  Pastikan HP sedang di layar biru **Downloading...**, coba kabel/port USB lain, buka **Zadig → Options → List All Devices**, pilih `Gadget Serial` / `Samsung Mobile USB...`, lalu pasang driver **`WinUSB`**.
- **HP reboot sendiri masuk ke Download Mode setelah ~3 menit:**
  Itu adalah **watchdog failsafe 180 detik** yang menjaga HP tetap aman. Penyebab paling sering: kartu microSD belum terbaca atau file `cheip-os-samsung-z2-sd.img.xz` hanya di-copy biasa ke microSD (harus ditulis sebagai *disk image* pakai Balena Etcher / Rufus / `dd`). Coba flash ulang microSD atau ganti kartu microSD lain.
- **Wi-Fi / Bluetooth belum muncul di boot pertama:**
  Tunggu ~15 detik atau restart 1× lagi. Firmware Marlin disalin otomatis dari partisi Tizen stok saat boot pertama. Jika partisi Tizen HP kamu sebelumnya pernah terhapus, salin manual 4 file Marlin dari backup ke `/lib/firmware/` di microSD.
- **Mau pakai Samsung Odin lagi di Windows setelah selesai pakai Heimdall/Zadig?**
  Saat HP di Download Mode, buka **Device Manager** di Windows → klik kanan perangkat `WinUSB` → **Uninstall device** (centang *Delete the driver software*) → cabut-colok kabel dan pasang ulang Samsung USB Driver resmi.

---

## Kredit & Lisensi

- **OS Induk:** [Cheip OS](https://github.com/cheipstudio-cmyk/cheip-os) oleh **Cheip Studio** (Eugenio Casale)
- **Basis Kernel Mainline SC7730/SC8830:** Kontributor komunitas mainline Linux
- **Port Samsung Z2 & Fitur Fork:** `rakoratsu`
- **Lisensi:** [GPL-3.0-or-later](LICENSE) (patch kernel di bawah Linux GPL-2.0)
