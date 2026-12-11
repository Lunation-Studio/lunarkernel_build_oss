# SPDX-License-Identifier: GPL-2.0
#
# Only the C helpers are built here. The Rust sources are built by
# rust/Makefile (patches/<branch>/0001-rust-build-the-lunar-crate.patch), next
# to the kernel crate. android16-6.12 uses csrc/v6_12.c, android17-6.18
# csrc/v6_18.c.

ifeq ($(VERSION).$(PATCHLEVEL),6.12)
lunar-helpers := csrc/v6_12
else
lunar-helpers := csrc/v6_18
endif

obj-$(CONFIG_LUNAR_RUST_LUNAR) += $(lunar-helpers).o

# Every global symbol of the helpers object must carry the lunar_rust_helper_
# prefix, so that it can never clash with a rust_helper_* of the kernel crate
# or with a C function of the kernel. __llvm_fs_discriminator__ is a weak marker
# that clang puts into every object built with the AutoFDO profile.
always-$(CONFIG_LUNAR_RUST_LUNAR) += $(lunar-helpers).prefix-ok
targets += $(lunar-helpers).prefix-ok

quiet_cmd_lunar_helper_prefix = CHECK   $<
      cmd_lunar_helper_prefix = \
	bad=$$($(NM) --defined-only --extern-only $< | \
		awk '$$3 !~ /^(__export_symbol_|__cfi_)?lunar_rust_helper_/ && \
		     $$3 != "__llvm_fs_discriminator__" { print $$3 }'); \
	if [ -n "$$bad" ]; then \
		echo "$<: global symbols without the lunar_rust_helper_ prefix:" $$bad >&2; \
		exit 1; \
	fi; \
	touch $@

$(obj)/$(lunar-helpers).prefix-ok: $(obj)/$(lunar-helpers).o FORCE
	$(call if_changed,lunar_helper_prefix)
