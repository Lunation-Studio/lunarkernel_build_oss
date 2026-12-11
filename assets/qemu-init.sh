#!/bin/busybox sh
export PATH=/bin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
echo "LUNAR-PROBE console" > /dev/console
exec >/dev/{{serial_device}} 2>&1 </dev/{{serial_device}}
echo "LUNAR-BOOT uname=$(uname -r)"
echo "LUNAR-BOOT cmdline=$(cat /proc/cmdline)"
echo "LUNAR-BOOT consoles=$(cat /proc/consoles | tr '\n' ';')"
