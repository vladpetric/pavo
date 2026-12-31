/* SPDX-License-Identifier: GPL-2.0 */
/*
 * ARCH_STATIC_BRANCH_ASM() for kernels before 6.13, which have it as C only:
 * the NOP that the kernel patches into a jump, and its __jump_table entry.
 */

#include <linux/jump_label.h>

#if !defined(ARCH_STATIC_BRANCH_ASM) && defined(CONFIG_X86_64)
#include <linux/stringify.h>
#include <asm/asm.h>
#include <asm/nops.h>

#define ARCH_STATIC_BRANCH_ASM(key, label)		\
	"1: .byte " __stringify(BYTES_NOP5) "\n\t"	\
	".pushsection __jump_table,  \"aw\" \n\t"	\
	_ASM_ALIGN "\n\t"				\
	".long 1b - . \n\t"				\
	".long " label " - . \n\t"			\
	_ASM_PTR " " key " - . \n\t"			\
	".popsection \n\t"
#endif
