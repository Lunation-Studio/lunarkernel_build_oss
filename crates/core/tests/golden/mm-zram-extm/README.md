# Compressed RAM Block Device

Built-in zram with Xiaomi's ExtM changes (idle levels, batched
writeback, low compression ratio tracking, per-memcg writeback
control). It registers the same "zram" block devices and the
"zram-control" class as the zram module, so the zram and
zsmalloc modules must not be loaded next to it: block them with
the kernel module blocklist. zsmalloc is built in as well.
