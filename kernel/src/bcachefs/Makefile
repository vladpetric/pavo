# PAVO's kbuild Makefile, from bcachefs's. Built as an external module (M=),
# where no .config has our options and we set them here.

ifdef KBUILD_EXTMOD
CONFIG_BCACHEFS_FS := m

# Our options: from the environment (ktest, build.vars), and quota as Kconfig
# defaults it, with CONFIG_QUOTA.
bcachefs-config-cppflags := \
	$(foreach o,DEBUG INJECT_TRANSACTION_RESTARTS PATH_TRACEPOINTS TESTS,$(if $(BCACHEFS_$(o)),-DCONFIG_BCACHEFS_$(o)=1)) \
	$(if $(CONFIG_QUOTA),-DCONFIG_BCACHEFS_QUOTA=1)
endif
# PAVO's: the shim has tests too
ccflags-y += $(filter -DCONFIG_BCACHEFS_TESTS=%,$(bcachefs-config-cppflags))

# The generated rust/extern.c includes our shim headers relative to fs/
# ("../os/linux_kernel/shim.h"); kbuild only adds this itself when building
# out of the source tree.
subdir-ccflags-y += -I$(src)

# BCACHEFS_WERROR=1: our warnings fatal, without CONFIG_WERROR for the whole
# kernel. Per-file -Wno-* waivers still apply.
ifeq ($(BCACHEFS_WERROR),1)
subdir-ccflags-y += -Werror
endif

obj-$(CONFIG_BCACHEFS_FS)	+= pavofs.o

pavofs-y		:=			\
	../os/linux_kernel/shim.o

include $(src)/Makefile.rust
