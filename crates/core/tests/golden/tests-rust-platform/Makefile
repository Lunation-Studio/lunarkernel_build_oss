# SPDX-License-Identifier: GPL-2.0

obj-$(CONFIG_LUNAR_TESTS_RUST_PLATFORM) += lunar_platform.o
lunar_platform-y := lunar_platform_main.o lunar_platform_soft.o

rustflags-y += --extern lunar --extern lunar_core
