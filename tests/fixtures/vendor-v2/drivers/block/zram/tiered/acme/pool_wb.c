// SPDX-License-Identifier: GPL-2.0
/* Stub of pool_wb.c for the vendor checker tests. */

static int pool_wb_register(void)
{
	return register_trace_android_rvh_swap_read_folio_bdev_sync(pool_wb_read, NULL);
}
