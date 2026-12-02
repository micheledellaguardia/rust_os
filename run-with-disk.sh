#!/bin/bash
# Boot RustOS in QEMU with a persistent FAT32 disk attached as Primary Slave IDE.
set -euo pipefail
cd "$(dirname "$0")"

DISK_IMG="disk.img"
if [ ! -f "$DISK_IMG" ]; then
    echo "Creating 32 MiB FAT32 disk image at $DISK_IMG..."
    dd if=/dev/zero of="$DISK_IMG" bs=1M count=32 status=none
    mkfs.vfat -F 32 "$DISK_IMG" >/dev/null
fi

exec ./run-image.sh rust_os.img -drive format=raw,file="$DISK_IMG",if=ide,index=1 "$@"
