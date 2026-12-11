# SPDX-License-Identifier: GPL-2.0

obj-$(CONFIG_LUNAR_TESTS_RUST_VH) += lunar_vh.o lunar_rvh.o
lunar_vh-y := lunar_vh_main.o lunar_vh_shim.o
lunar_rvh-y := lunar_rvh_main.o lunar_rvh_shim.o

rustflags-y += --extern lunar --extern lunar_core
