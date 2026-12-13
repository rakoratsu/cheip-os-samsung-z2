#!/bin/busybox sh
# Samsung Z2 (SM-Z200F, SC9830i) early initramfs /init
# - Sets up USB gadget rescue shell (CDC-ACM + CDC-NCM 172.16.42.1)
# - Protects internal eMMC (/dev/mmcblk0*) strictly read-only so stock Tizen stays untouched
# - Automatically copies SC2331 Marlin Wi-Fi/BT firmware from read-only Tizen eMMC
#   into microSD /lib/firmware/ on first boot (no proprietary blobs redistributed)
# - Boots Cheip OS rootfs from microSD (/dev/mmcblk1p2 or /dev/mmcblk1p1)
# - Arms the 180s PMIC hardware watchdog failsafe across switch_root

/bin/busybox mkdir -p /sbin /usr/bin /usr/sbin /dev /proc /sys /tmp /run /mnt
/bin/busybox --install -s
export PATH=/bin:/sbin:/usr/bin:/usr/sbin

mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
mkdir -p /dev/pts
mount -t devpts devpts /dev/pts
mount -t configfs configfs /sys/kernel/config
mount -t pstore pstore /sys/fs/pstore 2>/dev/null || true
mount -t debugfs debugfs /sys/kernel/debug 2>/dev/null || true

cat > /bin/disarm-failsafe <<'EOF'
#!/bin/sh
if [ -w /sys/module/restart/parameters/failsafe ]; then
    echo 0 > /sys/module/restart/parameters/failsafe
    echo "Hardware PMIC watchdog failsafe DISARMED."
    echo "SAFETY: HW failsafe DISARMED by host." > /dev/tty0 2>/dev/null || true
else
    echo "failsafe sysfs node not found!"
fi
EOF
chmod 755 /bin/disarm-failsafe

cat > /bin/reboot-download <<'EOF'
#!/bin/sh
echo "Rebooting Samsung Z2 into Download Mode..."
echo "REBOOTING INTO DOWNLOAD MODE..." > /dev/tty0 2>/dev/null || true
if [ -w /sys/module/restart/parameters/mode ]; then
    echo download > /sys/module/restart/parameters/mode
fi
sync
reboot -f
EOF
chmod 755 /bin/reboot-download

log() {
    echo "$*" > /dev/kmsg 2>/dev/null || true
    echo "$*" > /dev/tty0 2>/dev/null || true
}

# Copy SC2331 Marlin Wi-Fi/BT firmware from stock Tizen eMMC (strictly read-only)
# if any of the four required files are missing on the microSD rootfs.
sync_marlin_firmware() {
    fw_dst="/newroot/lib/firmware"
    mkdir -p "$fw_dst"

    if [ -s "$fw_dst/sc2331_fdl.bin" ] && \
       [ -s "$fw_dst/sc2331_fw.bin" ] && \
       [ -s "$fw_dst/scx35_pikeavivaltove_3M_MARLIN_connectivity_configure.ini" ] && \
       [ -s "$fw_dst/scx35_pikeavivaltove_3M_MARLIN_connectivity_calibration.ini" ]; then
        return 0
    fi

    log "FW: Extracting SC2331 Marlin firmware from stock Tizen eMMC (read-only)..."
    mkdir -p /mnt/tizen
    for part in /dev/mmcblk0p25 /dev/mmcblk0p23 /dev/mmcblk0p21 /dev/mmcblk0p22; do
        [ -b "$part" ] || continue
        blockdev --setro "$part" 2>/dev/null || true
        if mount -t ext4 -o ro,noload "$part" /mnt/tizen 2>/dev/null; then
            src="/mnt/tizen/lib/firmware"
            if [ -d "$src" ]; then
                if [ ! -s "$fw_dst/sc2331_fdl.bin" ]; then
                    if [ -s "$src/sc2331_fdl.bin" ]; then
                        cp "$src/sc2331_fdl.bin" "$fw_dst/sc2331_fdl.bin"
                    elif [ -s "$src/wcnfdl.bin" ]; then
                        cp "$src/wcnfdl.bin" "$fw_dst/sc2331_fdl.bin"
                    fi
                fi
                if [ ! -s "$fw_dst/sc2331_fw.bin" ]; then
                    if [ -s "$src/sc2331_fw.bin" ]; then
                        cp "$src/sc2331_fw.bin" "$fw_dst/sc2331_fw.bin"
                    elif [ -s "$src/wcnmodem.bin" ]; then
                        cp "$src/wcnmodem.bin" "$fw_dst/sc2331_fw.bin"
                    fi
                fi
                for ini in \
                    scx35_pikeavivaltove_3M_MARLIN_connectivity_configure.ini \
                    scx35_pikeavivaltove_3M_MARLIN_connectivity_calibration.ini; do
                    if [ ! -s "$fw_dst/$ini" ] && [ -s "$src/$ini" ]; then
                        cp "$src/$ini" "$fw_dst/$ini"
                    fi
                done
            fi
            umount /mnt/tizen 2>/dev/null || true
        fi
        if [ -s "$fw_dst/sc2331_fdl.bin" ] && \
           [ -s "$fw_dst/sc2331_fw.bin" ] && \
           [ -s "$fw_dst/scx35_pikeavivaltove_3M_MARLIN_connectivity_configure.ini" ] && \
           [ -s "$fw_dst/scx35_pikeavivaltove_3M_MARLIN_connectivity_calibration.ini" ]; then
            chmod 644 "$fw_dst"/sc2331_*.bin "$fw_dst"/scx35_pikeavivaltove_3M_MARLIN_*.ini 2>/dev/null || true
            log "FW: SC2331 Marlin firmware ready from $part."
            break
        fi
    done
    rmdir /mnt/tizen 2>/dev/null || true
}

log ""
log "=============================================="
log "  Samsung Z2 (SC9830i) Mainline Linux"
log "  $(uname -r) ($(nproc) CPU)"
log "=============================================="

# Rescue USB gadget: CDC-ACM (shell) + CDC-NCM (172.16.42.1)
G=/sys/kernel/config/usb_gadget/g1
mkdir -p $G/strings/0x409 $G/configs/c.1/strings/0x409
echo 0x18d1 > $G/idVendor
echo 0xd001 > $G/idProduct
echo "Samsung Z2" > $G/strings/0x409/manufacturer
echo "Z2 Mainline Rescue" > $G/strings/0x409/product
echo "Z200F-MAINLINE" > $G/strings/0x409/serialnumber
echo "ACM+NCM" > $G/configs/c.1/strings/0x409/configuration
echo 500 > $G/configs/c.1/MaxPower

mkdir -p $G/functions/acm.usb0
mkdir -p $G/functions/ncm.usb0
echo 02:00:00:98:30:01 > $G/functions/ncm.usb0/dev_addr
echo 02:00:00:98:30:02 > $G/functions/ncm.usb0/host_addr
ln -s $G/functions/acm.usb0 $G/configs/c.1/
ln -s $G/functions/ncm.usb0 $G/configs/c.1/

udc=""
for i in $(seq 1 30); do
    udc=$(ls /sys/class/udc 2>/dev/null | head -n 1)
    [ -n "$udc" ] && break
    sleep 0.1
done

if [ -n "$udc" ]; then
    log "USB: binding gadget to UDC $udc"
    echo "$udc" > $G/UDC
    for r in /sys/class/usb_role/*/role; do
        [ -e "$r" ] && echo device > "$r" 2>/dev/null || true
    done
else
    log "USB: WARNING - no UDC found!"
fi

ip link set lo up
ifname=$(cat $G/functions/ncm.usb0/ifname 2>/dev/null)
if [ -n "$ifname" ] && ip link show "$ifname" >/dev/null 2>&1; then
    ip addr add 172.16.42.1/24 dev "$ifname"
    ip link set "$ifname" up
    cat > /run/udhcpd.conf <<EOF
start 172.16.42.2
end 172.16.42.2
interface $ifname
max_leases 1
lease_file /run/udhcpd.leases
option subnet 255.255.255.0
option lease 86400
EOF
    touch /run/udhcpd.leases
    udhcpd /run/udhcpd.conf
    log "NET: $ifname up at 172.16.42.1 (DHCP -> .2)"
    telnetd -b 172.16.42.1 -l /bin/sh
fi

# Protect all internal eMMC partitions read-only immediately
for i in $(seq 1 15); do
    [ -b /dev/mmcblk0 ] && break
    sleep 0.1
done
for d in /dev/mmcblk0*; do
    [ -b "$d" ] && blockdev --setro "$d" 2>/dev/null || true
done

# Wait briefly for microSD (mmcblk1) and switch_root to Cheip OS if present
for i in $(seq 1 30); do
    [ -b /dev/mmcblk1p2 ] || [ -b /dev/mmcblk1p1 ] && break
    sleep 0.1
done

for dev in /dev/mmcblk1p2 /dev/mmcblk1p1; do
    if [ -b "$dev" ]; then
        mkdir -p /newroot
        if mount -t ext4 -o rw,noatime "$dev" /newroot 2>/dev/null; then
            if [ -f /newroot/etc/cheip-z2-rootfs ] && [ -x /newroot/sbin/init ]; then
                log "BOOT: Cheip OS rootfs found on $dev!"
                sync_marlin_firmware
                sed -i 's/^ttyMSM0::/#ttyMSM0::/' /newroot/etc/inittab 2>/dev/null || true
                mkdir -p /newroot/etc/NetworkManager/conf.d
                printf '[keyfile]\nunmanaged-devices=interface-name:usb*;interface-name:rndis*\n' > /newroot/etc/NetworkManager/conf.d/99-unmanaged-usb.conf
                echo 180 > /sys/module/restart/parameters/failsafe 2>/dev/null || true
                killall telnetd udhcpd 2>/dev/null || true
                if [ -n "$ifname" ]; then
                    ip addr flush dev "$ifname" 2>/dev/null || true
                    ip link set "$ifname" down 2>/dev/null || true
                fi
                echo "" > "$G/UDC" 2>/dev/null || true
                mkdir -p /newroot/dev /newroot/proc /newroot/sys /newroot/run
                mount --move /dev /newroot/dev
                mount --move /proc /newroot/proc
                mount --move /sys /newroot/sys
                exec switch_root -c /dev/console /newroot /sbin/init
            fi
            umount /newroot 2>/dev/null || true
        fi
    fi
done

# Fallback rescue shell on USB CDC-ACM (/dev/ttyGS0)
log "RESCUE SHELL READY! Insert Cheip OS microSD or run 'reboot-download'."
(
    while :; do
        if [ -c /dev/ttyGS0 ]; then
            setsid -c sh -l <>/dev/ttyGS0 >&0 2>&1
        fi
        sleep 1
    done
) &

while :; do
    sleep 3600
done
