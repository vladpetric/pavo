/* SPDX-License-Identifier: GPL-2.0 */

#include "../../static_branch_asm.h"

// Cut here.

::kernel::concat_literals!(ARCH_STATIC_BRANCH_ASM("{symb} + {off} + {branch}", "{l_yes}"))
