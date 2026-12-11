# SPDX-License-Identifier: GPL-2.0
# generated_table.h, generated_blobs.S and blobs/ are written by the build tool.
obj-$(CONFIG_LUNAR_CORE_MODULE_SWAP) += lunar_module_swap.o generated_blobs.o

# -U: GNU C predefines linux and unix, which would expand inside the path.
AFLAGS_generated_blobs.o := -Ulinux -Uunix -DLUNAR_SWAP_BLOBS=$(srctree)/$(src)/blobs
$(obj)/generated_blobs.o: $(wildcard $(srctree)/$(src)/blobs/*.ko.zst)
