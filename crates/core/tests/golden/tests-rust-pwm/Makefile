# SPDX-License-Identifier: GPL-2.0

obj-$(CONFIG_LUNAR_TESTS_RUST_PWM) += lunar_pwm.o
lunar_pwm-y := lunar_pwm_main.o lunar_pwm_soft.o

rustflags-y += --extern lunar --extern lunar_core
