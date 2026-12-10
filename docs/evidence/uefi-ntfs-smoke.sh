#!/usr/bin/env bash
# Boot the release helper from a file-backed USB device. Requires GNU binutils,
# wimlib-imagex, mkntfs, sfdisk, x86 QEMU and the OVMF 4M firmware pair.
set -euo pipefail
helper="$(dirname "$(realpath "$0")")/../../assets/uefi-ntfs.img"
firmware="${OVMF_DIR:-/usr/share/OVMF}"
work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT
cd "$work"
mkdir -p payload/EFI/BOOT
cat > probe.s <<'ASM'
.text
.globl probe
probe:
    lea marker(%rip), %rsi
    mov $0xe9, %dx
next_byte:
    lodsb
    test %al, %al
    jz finished
    out %al, %dx
    jmp next_byte
finished:
    mov $0xf4, %dx
    mov $0x21, %eax
    out %eax, %dx
    hlt
marker: .asciz "RUFUS_AUDIT_NTFS_BOOT_OK"
ASM
as --64 probe.s -o probe.o
ld -mi386pep --subsystem 10 --entry probe --image-base 0 \
    -o payload/EFI/BOOT/BOOTX64.EFI probe.o
wimlib-imagex capture payload probe.wim --compress=none >/dev/null
truncate -s 48M main.ntfs
mkntfs -F -Q -q -s 512 -L PROBE main.ntfs
wimlib-imagex apply probe.wim 1 main.ntfs >/dev/null
truncate -s 64M control.raw
sfdisk control.raw >/dev/null <<'GPT'
label: gpt
unit: sectors

start=2048, size=98304, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name="Main Data Partition"
start=100352, size=2048, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name="UEFI:NTFS", attrs="63"
GPT
dd if=main.ntfs of=control.raw bs=1M seek=1 conv=notrunc status=none
cp --sparse=always control.raw helper.raw
dd if="$helper" of=helper.raw bs=1M seek=49 conv=notrunc status=none

boot() {
    local disk="$1"
    cp "$firmware/OVMF_VARS_4M.fd" vars.fd
    timeout 32 qemu-system-x86_64 -machine q35,accel=tcg -m 192 -nodefaults \
        -display none -serial "file:$disk.serial" -nic none -no-reboot -device VGA \
        -drive "if=pflash,format=raw,readonly=on,file=$firmware/OVMF_CODE_4M.fd" \
        -drive if=pflash,format=raw,file=vars.fd -device qemu-xhci \
        -drive "if=none,id=stick,format=raw,readonly=on,file=$disk" \
        -device usb-storage,drive=stick,bootindex=1 \
        -chardev "file,id=marker,path=$disk.marker" \
        -device isa-debugcon,iobase=0xe9,chardev=marker \
        -device isa-debug-exit,iobase=0xf4,iosize=4
}

status=0
boot helper.raw || status=$?
# isa-debug-exit encodes 0x21 as process exit 67.
if [[ "$status" != 67 || "$(cat helper.raw.marker)" != RUFUS_AUDIT_NTFS_BOOT_OK ]] ||
   ! grep -Fq 'Found NTFS target partition' helper.raw.serial; then
    cat helper.raw.serial >&2
    exit 1
fi
status=0
boot control.raw || status=$?
if [[ "$status" != 124 || -s control.raw.marker ]] || ! grep -Fq 'Shell>' control.raw.serial; then
    cat control.raw.serial >&2
    exit 1
fi
echo 'PASS: The helper launched the NTFS payload. The empty helper partition reached the firmware shell.'
