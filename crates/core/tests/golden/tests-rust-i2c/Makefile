# SPDX-License-Identifier: GPL-2.0

obj-$(CONFIG_LUNAR_TESTS_RUST_I2C) += lunar_i2c.o
lunar_i2c-y := lunar_i2c_main.o lunar_i2c_soft.o

rustflags-y += --extern lunar --extern lunar_core
