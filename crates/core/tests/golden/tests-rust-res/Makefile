# SPDX-License-Identifier: GPL-2.0

obj-$(CONFIG_LUNAR_TESTS_RUST_RES) += lunar_res.o
lunar_res-y := lunar_res_main.o lunar_res_soft.o

rustflags-y += --extern lunar --extern lunar_core
