# SPDX-License-Identifier: GPL-2.0
ccflags-y += -I$(src)/include

obj-$(CONFIG_LUNAR_MM_ZRAM_TIERED) += zsmalloc.o zram.o
zram-y := zcomp.o zram_drv.o
zram-$(CONFIG_LUNAR_MM_ZRAM_TIERED_BACKEND_LZO) += backend/backend_lzorle.o backend/backend_lzo.o
zram-$(CONFIG_LUNAR_MM_ZRAM_TIERED_BACKEND_LZ4) += backend/backend_lz4.o
zram-$(CONFIG_LUNAR_MM_ZRAM_TIERED_LZ4_NEON) += backend/lz4_neon.o backend/lz4armv8.o
zram-$(CONFIG_LUNAR_MM_ZRAM_TIERED_BACKEND_ZSTD) += backend/backend_zstd.o
zram-$(CONFIG_LUNAR_MM_ZRAM_TIERED_CODEC_A) += backend/backend_codec_a.o
CFLAGS_backend/backend_codec_a.o += -O3
obj-$(CONFIG_LUNAR_MM_ZRAM_TIERED_CODEC_B) += backend/codec_b/
zram-$(CONFIG_LUNAR_MM_ZRAM_TIERED_CODEC_B) += backend/backend_codec_b.o
CFLAGS_backend/backend_codec_b.o += -I$(src)/backend/codec_b/include
zram-$(CONFIG_LUNAR_MM_ZRAM_TIERED_DEDUP) += page_reuse.o
zram-$(CONFIG_LUNAR_MM_ZRAM_TIERED_MEMCG) += acme/item_list.o acme/pool_group.o acme/memctl.o
zram-$(CONFIG_LUNAR_MM_ZRAM_TIERED_MEMCG_WRITEBACK) += acme/pool_wb.o
zram-$(CONFIG_LUNAR_MM_ZRAM_TIERED_RECLAIM_WORKER) += acme/reclaim_worker.o
zram-$(CONFIG_LUNAR_MM_ZRAM_TIERED_CACHE_LIMIT) += acme/cache_limit.o
